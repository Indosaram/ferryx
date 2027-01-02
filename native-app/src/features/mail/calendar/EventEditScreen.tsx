import { usePreventRemove } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { isCalendarReadOnly } from "../../../../../ui/src/mail/app/components/calendar/eventReadOnly";
import {
  EmptyState,
  ErrorNote,
  headerActions,
  Icon,
  Loading,
  type MenuAction,
  Row,
  RowGroup,
  Screen,
  space,
  SwitchRow,
  TextField,
  Touch,
  TOUCH,
  useTheme,
} from "../../../ui";
import { RecipientField, type RecipientHandle } from "../compose/RecipientField";
import { mailError, useAccounts, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { registerDateTimePicker } from "./DateTimeSheet";
import { editWords as say } from "./editWords";
import {
  deviceTimeZone,
  diffEvents,
  EVENT_COLORS,
  type EventForm,
  eventToForm,
  type EventType,
  formatFormDate,
  formatInZone,
  formToCreateRequest,
  formToUpdateRequest,
  isFormDirty,
  isoToZonedDateTime,
  newEventForm,
  parseDateTimeLocal,
  rebaseForm,
  toggleAllDay,
  validateEventForm,
  zonedToIso,
} from "./form";
import { registerGuestTimes } from "./GuestTimesSheet";
import { notifyCalendarChange, timeZoneChoices } from "./model";

type Props = NativeStackScreenProps<MailParams, "MailEventEdit">;

const TRAVEL_OPTIONS = [0, 15, 30, 45, 60] as const;
const EVENT_TYPES: readonly EventType[] = ["default", "outOfOffice", "focusTime"];
const REMINDER_PRESETS = [5, 10, 15, 30, 60, 120, 1440, 2880] as const;
const CONFLICT_DEBOUNCE_MS = 400;

function formatConflictTime(event: Wire.CalendarEvent, timeZone: string): string {
  const startMs = Date.parse(event.dtstart);
  if (Number.isNaN(startMs)) return "";
  const startText = formatInZone(new Date(startMs), timeZone);
  if (!event.dtend) return startText;
  const endMs = Date.parse(event.dtend);
  if (Number.isNaN(endMs)) return startText;
  const endTime = new Intl.DateTimeFormat(undefined, {
    timeZone,
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  }).format(new Date(endMs));
  return `${startText} - ${endTime}`;
}

export function EventEditScreen({ navigation, route: { params } }: Props) {
  const { source } = useMailStore();
  const accountsRead = useAccounts();
  const notices = useNotices();
  const { colors } = useTheme();

  const isEdit = "id" in params;
  const editId = isEdit ? params.id : null;
  const editScope = isEdit ? params.scope : undefined;
  const [localTz] = useState(deviceTimeZone);

  const [opened, setOpened] = useState<Wire.CalendarEvent | null>(null);
  const [form, setForm] = useState<EventForm | null>(() =>
    isEdit ? null : newEventForm({ start: params.start, allDay: false, timeZone: localTz }),
  );
  const [baseline, setBaseline] = useState(form);
  const [loadFailed, setLoadFailed] = useState(false);
  const [calendars, setCalendars] = useState<readonly Wire.GoogleCalendarEntry[]>([]);
  const [categories, setCategories] = useState<readonly Wire.CalendarCategory[]>([]);
  const [metaFailed, setMetaFailed] = useState(false);
  const [conflicts, setConflicts] = useState<readonly Wire.CalendarEvent[]>([]);
  const [saving, setSaving] = useState(false);
  const [showErrors, setShowErrors] = useState(false);
  const [saved, setSaved] = useState(false);

  const guestsRef = useRef<RecipientHandle>(null);
  const savingRef = useRef(false);
  const mountedRef = useRef(true);
  const eventSeqRef = useRef(0);
  const metaSeqRef = useRef(0);
  const conflictSeqRef = useRef(0);
  const disposersRef = useRef(new Set<() => void>());

  useEffect(() => {
    mountedRef.current = true;
    const disposers = disposersRef.current;
    return () => {
      mountedRef.current = false;
      for (const dispose of disposers) dispose();
      disposers.clear();
    };
  }, []);

  const defaultAccountId = useMemo(() => {
    const list = accountsRead.value;
    if (!list || list.length === 0) return null;
    return list.find((a) => a.auth_type === "oauth2_gmail")?.id ?? list[0]?.id ?? null;
  }, [accountsRead.value]);

  const accountId = isEdit ? (opened?.account_id ?? null) : defaultAccountId;

  const loadEvent = useCallback(() => {
    if (!editId) return;
    const seq = ++eventSeqRef.current;
    setLoadFailed(false);
    source.call("GetCalendarEvent", editId).then(
      (event) => {
        if (!mountedRef.current || seq !== eventSeqRef.current) return;
        const initial = eventToForm(event, localTz);
        setOpened(event);
        setForm(initial);
        setBaseline(initial);
      },
      (error: unknown) => {
        if (!mountedRef.current || seq !== eventSeqRef.current) return;
        console.warn("[calendar] event could not be read", mailError(error).code);
        setLoadFailed(true);
      },
    );
  }, [editId, localTz, source]);

  useEffect(() => {
    loadEvent();
  }, [loadEvent]);

  // Load default reminder for new events without clobbering user edits.
  useEffect(() => {
    if (isEdit) return;
    let active = true;
    source.call("GetAppSetting", "calendar.default_reminder_minutes").then(
      (val) => {
        if (!active || !mountedRef.current || !val) return;
        const mins = Number(val);
        if (!Number.isFinite(mins) || mins <= 0) return;
        const next = [{ method: "popup" as const, minutes: Math.round(mins) }];
        setBaseline((b) => (b ? { ...b, reminders: next } : b));
        setForm((prev) =>
          prev && prev.reminders.length === 1 && prev.reminders[0]?.minutes === 10 ? { ...prev, reminders: next } : prev,
        );
      },
      () => {},
    );
    return () => {
      active = false;
    };
  }, [isEdit, source]);

  const loadMeta = useCallback(() => {
    if (!accountId) return;
    const seq = ++metaSeqRef.current;
    setMetaFailed(false);
    Promise.all([
      source.call("ListAccountCalendars", accountId),
      source.call("ListCalendarCategories", accountId),
    ]).then(
      ([cals, cats]) => {
        if (!mountedRef.current || seq !== metaSeqRef.current) return;
        const writable = cals.filter((calendar) => !isCalendarReadOnly(calendar.calendar_id, cals));
        setCalendars(writable);
        setCategories(cats);
        if (!isEdit) {
          const preferred = writable.find((c) => c.is_primary)?.calendar_id ?? writable[0]?.calendar_id ?? "";
          if (preferred) {
            setBaseline((b) => (b && !b.calendarId ? { ...b, calendarId: preferred } : b));
            setForm((prev) => (prev && !prev.calendarId ? { ...prev, calendarId: preferred } : prev));
          }
        }
      },
      (error: unknown) => {
        if (!mountedRef.current || seq !== metaSeqRef.current) return;
        console.warn("[calendar] calendars or categories could not be read", mailError(error).code);
        setMetaFailed(true);
      },
    );
  }, [accountId, isEdit, source]);

  useEffect(() => {
    loadMeta();
  }, [loadMeta]);

  const validation = useMemo(() => (form ? validateEventForm(form) : { ok: false }), [form]);

  const timed = form && !form.allDay && form.end && !validation.start && !validation.end ? form : null;
  const startIso = timed && zonedToIso(timed.start, timed.timeZone);
  const endIso = timed && zonedToIso(timed.end, timed.timeZone);
  useEffect(() => {
    if (!accountId || !startIso || !endIso) {
      setConflicts([]);
      return;
    }
    const seq = ++conflictSeqRef.current;
    const timer = setTimeout(() => {
      source.call("CheckEventConflict", accountId, startIso, endIso, opened?.id ?? "").then(
        (found) => {
          if (mountedRef.current && seq === conflictSeqRef.current) setConflicts(found);
        },
        (error: unknown) => console.warn("[calendar] conflict check failed", mailError(error).code),
      );
    }, CONFLICT_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [accountId, startIso, endIso, opened?.id, source]);

  const dirty = useMemo(() => (form && baseline ? isFormDirty(form, baseline) : false), [baseline, form]);

  usePreventRemove(dirty && !saved, ({ data }) => {
    Alert.alert(say.discard.title, say.discard.message, [
      { text: say.discard.keep, style: "cancel" },
      { text: say.discard.action, style: "destructive", onPress: () => navigation.dispatch(data.action) },
    ]);
  });
  // Leaves once nothing holds the screen back. The events of a changed series may have other ids now.
  useEffect(() => {
    if (saved) navigation.pop(editScope === "all" ? 2 : 1);
  }, [editScope, navigation, saved]);

  const patch = useCallback((next: Partial<EventForm>) => {
    setForm((prev) => (prev ? { ...prev, ...next } : prev));
  }, []);

  const commitUpdate = useCallback(
    async (currentForm: EventForm, baseEvent: Wire.CalendarEvent) => {
      if (savingRef.current) return;
      savingRef.current = true;
      setSaving(true);
      try {
        await source.call("UpdateCalendarEvent", formToUpdateRequest(currentForm, baseEvent, editScope));
        notifyCalendarChange();
        notices.say(say.updated);
        setSaved(true);
      } catch (error) {
        console.warn("[calendar] event update failed", mailError(error).code);
        notices.fail(say.saveFailed);
      } finally {
        savingRef.current = false;
        if (mountedRef.current) setSaving(false);
      }
    },
    [editScope, notices, source],
  );

  const handleSave = useCallback(async () => {
    if (savingRef.current || !form || !accountId) return;
    const finishedGuests = guestsRef.current ? guestsRef.current.finish() : form.guests;
    const currentForm = finishedGuests === form.guests ? form : { ...form, guests: finishedGuests };
    if (!validateEventForm(currentForm).ok) {
      setShowErrors(true);
      return;
    }

    if (!isEdit || !opened) {
      savingRef.current = true;
      setSaving(true);
      try {
        await source.call("CreateCalendarEvent", formToCreateRequest(currentForm, accountId));
        notifyCalendarChange();
        notices.say(say.created);
        setSaved(true);
      } catch (error) {
        console.warn("[calendar] event create failed", mailError(error).code);
        notices.fail(say.saveFailed);
      } finally {
        savingRef.current = false;
        if (mountedRef.current) setSaving(false);
      }
      return;
    }

    savingRef.current = true;
    setSaving(true);
    let latest: Wire.CalendarEvent;
    try {
      latest = await source.call("GetCalendarEvent", opened.id);
    } catch (error) {
      console.warn("[calendar] event check before save failed", mailError(error).code);
      notices.fail(say.checkFailed);
      savingRef.current = false;
      if (mountedRef.current) setSaving(false);
      return;
    }

    if (!mountedRef.current) {
      savingRef.current = false;
      return;
    }

    const changes = diffEvents(opened, latest, localTz);
    savingRef.current = false;
    setSaving(false);

    if (changes.length === 0) {
      await commitUpdate(currentForm, opened);
      return;
    }

    const changedNames = changes.map((c) => say.fieldNames[c.field]).join(", ");
    Alert.alert(say.changed.title, say.changed.message(changedNames), [
      { text: say.cancel, style: "cancel" },
      {
        text: say.changed.useLatest,
        onPress: () => {
          const fresh = eventToForm(latest, localTz);
          setOpened(latest);
          setForm(fresh);
          setBaseline(fresh);
          setShowErrors(false);
          notices.say(say.loadedLatest);
        },
      },
      {
        text: say.changed.keepMine,
        onPress: () => void commitUpdate(rebaseForm(currentForm, eventToForm(opened, localTz), eventToForm(latest, localTz)), latest),
      },
    ]);
  }, [accountId, commitUpdate, form, isEdit, localTz, notices, opened, source]);

  useLayoutEffect(() => {
    navigation.setOptions({
      title: isEdit ? say.editTitle : say.newTitle,
      ...headerActions(accountId ? [{ icon: "check", label: isEdit ? say.save : say.create, onPress: () => void handleSave() }] : []),
    });
  }, [accountId, handleSave, isEdit, navigation]);

  function track(dispose: () => void) {
    disposersRef.current.add(dispose);
    return () => {
      dispose();
      disposersRef.current.delete(dispose);
    };
  }

  function openPicker(field: "start" | "end") {
    if (!form) return;
    let cleanup = () => {};
    const reg = registerDateTimePicker((next) => {
      cleanup();
      patch({ [field]: next });
    });
    cleanup = track(reg.dispose);
    navigation.navigate("MailEventDateTime", {
      token: reg.token,
      title: field === "start" ? say.fields.starts : say.fields.ends,
      value: field === "start" ? form.start : form.end || form.start,
      allDay: form.allDay,
      min: field === "end" && form.start ? form.start : undefined,
      allowClear: field === "end",
    });
  }

  function openGuestTimes() {
    if (!form || !accountId) return;
    const currentGuests = guestsRef.current ? guestsRef.current.finish() : form.guests;
    let cleanup = () => {};
    const reg = registerGuestTimes({
      onPick: (start, end) => {
        cleanup();
        setForm((prev) =>
          prev
            ? {
                ...prev,
                start: parseDateTimeLocal(start) ? start : isoToZonedDateTime(start, prev.timeZone),
                end: parseDateTimeLocal(end) ? end : isoToZonedDateTime(end, prev.timeZone),
              }
            : prev,
        );
      },
    });
    cleanup = track(reg.dispose);
    navigation.navigate("MailEventGuestTimes", {
      token: reg.token,
      guests: [...currentGuests],
      start: form.start,
      end: form.end,
      timeZone: form.timeZone,
      accountId,
    });
  }

  if (isEdit) {
    if (loadFailed) return <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: loadEvent }} />;
    if (!form) return <Loading label={say.loading} />;
  } else {
    if (accountsRead.value === null && accountsRead.reading) return <Loading label={say.loading} />;
    if (accountsRead.error && !accountsRead.value) {
      return <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void accountsRead.refresh() }} />;
    }
    if (!accountId) return <EmptyState title={say.noAccount} />;
  }

  if (!form) return <Loading label={say.loading} />;

  const summaryError = showErrors && validation.summary === "required" ? say.validation.summaryRequired : undefined;
  const startError =
    validation.start === "dstGap"
      ? say.validation.startDstGap
      : showErrors && validation.start === "required"
        ? say.validation.startRequired
        : showErrors && validation.start === "invalid"
          ? say.validation.startInvalid
          : undefined;
  const endError =
    validation.end === "beforeStart"
      ? say.validation.endBeforeStart
      : validation.end === "dstGap"
        ? say.validation.endDstGap
        : showErrors && validation.end === "invalid"
          ? say.validation.endInvalid
          : undefined;

  const zones = timeZoneChoices(localTz);
  if (!zones.some(({ id }) => id === form.timeZone)) zones.push({ id: form.timeZone, label: form.timeZone });
  const tzChoices: MenuAction[] = zones.map(({ id, label }) => ({ label, selected: form.timeZone === id, onSelect: () => patch({ timeZone: id }) }));
  const tzLabel = zones.find(({ id }) => id === form.timeZone)?.label;

  const calendarChoices: MenuAction[] = calendars.map((c) => ({
    label: c.summary,
    selected: form.calendarId === c.calendar_id,
    onSelect: () => patch({ calendarId: c.calendar_id }),
  }));
  const calendarLabel = calendars.find((c) => c.calendar_id === form.calendarId)?.summary ?? say.fields.none;

  const categoryChoices: MenuAction[] = [
    { label: say.fields.none, selected: form.category === "", onSelect: () => patch({ category: "" }) },
    ...categories.map((c) => ({
      label: c.name,
      selected: form.category === c.name,
      onSelect: () => patch({ category: c.name }),
    })),
  ];

  const travelChoices: MenuAction[] = TRAVEL_OPTIONS.map((minutes) => ({
    label: minutes === 0 ? say.travel.none : say.travel.minutes(minutes),
    selected: form.travelTime === minutes,
    onSelect: () => patch({ travelTime: minutes }),
  }));

  const eventTypeChoices: MenuAction[] = EVENT_TYPES.map((t) => ({
    label: say.eventTypes[t],
    selected: form.eventType === t,
    onSelect: () => patch({ eventType: t }),
  }));

  const addReminderChoices: MenuAction[] = REMINDER_PRESETS.map((minutes) => ({
    label: say.reminderLabel(minutes),
    onSelect: () => patch({ reminders: [...form.reminders, { method: "popup", minutes }] }),
  }));

  return (
    <Screen testID="event-edit-screen">
      <View style={styles.body}>
        {saving ? <Loading inline label={say.saving} /> : null}
        {metaFailed ? <ErrorNote message={say.calendarsFailed} action={{ label: say.retry, onPress: loadMeta }} /> : null}
        {conflicts.length > 0 ? (
          <RowGroup title={say.conflicts.title(conflicts.length)}>
            {conflicts.map((c) => (
              <Row
                key={c.id}
                testID={`conflict-${c.id}`}
                icon="alert"
                title={c.summary || say.conflicts.untitled}
                value={formatConflictTime(c, form.timeZone)}
              />
            ))}
          </RowGroup>
        ) : null}

        <View style={styles.fields}>
          <TextField
            testID="event-summary"
            label={say.fields.summary}
            placeholder={say.fields.summaryPlaceholder}
            value={form.summary}
            error={summaryError}
            onChangeText={(summary) => patch({ summary })}
          />
          <TextField
            testID="event-location"
            label={say.fields.location}
            placeholder={say.fields.locationPlaceholder}
            value={form.location}
            onChangeText={(location) => patch({ location })}
          />
          <TextField
            testID="event-description"
            label={say.fields.description}
            placeholder={say.fields.descriptionPlaceholder}
            value={form.description}
            multiline
            onChangeText={(description) => patch({ description })}
          />
        </View>

        <RowGroup title={say.sections.when} footer={endError ?? startError}>
          <SwitchRow
            testID="event-all-day"
            title={say.fields.allDay}
            icon="clock"
            // A series stays all day or timed.
            disabled={editScope === "all"}
            on={form.allDay}
            onChange={(next) => setForm((prev) => (prev ? toggleAllDay(prev, next) : prev))}
          />
          <Row
            testID="event-start"
            title={say.fields.starts}
            icon="calendar"
            value={formatFormDate(form.start, form.allDay, form.timeZone)}
            opens
            onPress={() => openPicker("start")}
          />
          <Row
            testID="event-end"
            title={say.fields.ends}
            icon="calendar"
            value={form.end ? formatFormDate(form.end, form.allDay, form.timeZone) : say.fields.noEnd}
            opens
            onPress={() => openPicker("end")}
          />
          {!form.allDay ? (
            <Row testID="event-timezone" title={say.fields.timeZone} icon="globe" value={tzLabel} choices={tzChoices} />
          ) : null}
        </RowGroup>

        <RowGroup title={say.sections.people}>
          <RecipientField
            ref={guestsRef}
            testID="event-guests"
            label={say.fields.guests}
            value={form.guests}
            onChange={(guests) => patch({ guests })}
            accountId={accountId}
          />
          {!form.allDay ? (
            <Row testID="event-guest-times" title={say.fields.guestTimes} icon="search" opens onPress={openGuestTimes} />
          ) : null}
        </RowGroup>

        <RowGroup title={say.sections.details}>
          {calendars.length > 0 ? (
            <Row testID="event-calendar" title={say.fields.calendar} icon="calendar" value={calendarLabel} choices={calendarChoices} />
          ) : null}
          <Row
            testID="event-category"
            title={say.fields.category}
            icon="label"
            value={form.category || say.fields.none}
            choices={categoryChoices}
          />
          <Row
            testID="event-travel-time"
            title={say.fields.travelTime}
            icon="clock"
            value={form.travelTime ? say.travel.minutes(form.travelTime) : say.travel.none}
            choices={travelChoices}
          />
          <Row
            testID="event-type"
            title={say.fields.eventType}
            icon="info"
            value={say.eventTypes[form.eventType]}
            choices={eventTypeChoices}
          />
          {!isEdit ? (
            <SwitchRow
              testID="event-add-meet"
              title={say.fields.addMeet}
              icon="link"
              on={form.addMeet}
              onChange={(addMeet) => patch({ addMeet })}
            />
          ) : null}
        </RowGroup>

        <RowGroup title={say.sections.reminders}>
          {form.reminders.map((rem, idx) => (
            <Row
              key={`${rem.minutes}-${idx}`}
              testID={`event-reminder-${idx}`}
              icon="notifications"
              title={say.reminderLabel(rem.minutes)}
              choices={[
                {
                  label: say.fields.removeReminder,
                  icon: "delete",
                  destructive: true,
                  onSelect: () => patch({ reminders: form.reminders.filter((_, i) => i !== idx) }),
                },
              ]}
            />
          ))}
          <Row testID="event-add-reminder" icon="add" title={say.fields.addReminder} choices={addReminderChoices} />
        </RowGroup>

        <RowGroup title={say.sections.color}>
          <View style={styles.swatches} accessibilityRole="radiogroup" accessibilityLabel={say.fields.color}>
            {EVENT_COLORS.map(({ value, key }) => {
              const selected = form.color === value;
              return (
                <Touch
                  key={key}
                  testID={`event-color-${key}`}
                  accessibilityRole="radio"
                  accessibilityState={{ checked: selected }}
                  accessibilityLabel={say.colors[key]}
                  feedback="dim"
                  round
                  onPress={() => patch({ color: value })}
                  style={[
                    styles.swatchHit,
                    selected && { borderColor: colors.link, borderWidth: 2 },
                  ]}
                >
                  <View style={[styles.swatch, { backgroundColor: value || colors.primary }]}>
                    {selected ? <Icon name="check" size={16} color="onPrimary" /> : null}
                  </View>
                </Touch>
              );
            })}
          </View>
        </RowGroup>

      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m, paddingBottom: space.xl },
  fields: { gap: space.m, marginBottom: space.m },
  swatches: { flexDirection: "row", flexWrap: "wrap", gap: space.s, paddingHorizontal: space.l, paddingVertical: space.m },
  swatchHit: { width: TOUCH, height: TOUCH, borderRadius: TOUCH / 2, alignItems: "center", justifyContent: "center" },
  swatch: { width: 30, height: 30, borderRadius: 15, alignItems: "center", justifyContent: "center" },
});
