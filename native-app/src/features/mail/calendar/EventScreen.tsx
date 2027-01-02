import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Alert, Linking, Share, StyleSheet, View } from "react-native";

import { isEventReadOnly } from "../../../../../ui/src/mail/app/components/calendar/eventReadOnly";
import { parseAllDayDate } from "../../../../../ui/src/mail/app/utils/calendarDate";
import {
  Button,
  EmptyState,
  ErrorNote,
  headerActions,
  Icon,
  type IconName,
  Loading,
  radius,
  Row,
  RowGroup,
  Screen,
  space,
  Status,
  type StatusProps,
  Text,
  useTheme,
} from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { eventWords as say } from "./eventWords";
import { notifyCalendarChange, subscribeCalendarChange } from "./model";

type Props = NativeStackScreenProps<MailParams, "MailEvent">;

export type RsvpChoice = "accepted" | "tentative" | "declined";
export const RSVP_CHOICES: readonly RsvpChoice[] = ["accepted", "tentative", "declined"];

export type ParsedAttendee = {
  email?: string;
  displayName?: string;
  responseStatus?: string;
  organizer?: boolean;
};

const LONG_DATE: Intl.DateTimeFormatOptions = { weekday: "long", year: "numeric", month: "long", day: "numeric" };
const SHORT_DATE: Intl.DateTimeFormatOptions = { weekday: "short", year: "numeric", month: "short", day: "numeric" };
const TIME_ONLY: Intl.DateTimeFormatOptions = { hour: "2-digit", minute: "2-digit", hourCycle: "h23" };

/** Last covered day of an all-day event (dtend is exclusive), or null for a single-day event. */
export function allDayLastDay(dtstart: string, dtend: string): Date | null {
  const start = parseAllDayDate(dtstart.slice(0, 10));
  const end = parseAllDayDate(dtend.slice(0, 10));
  const last = new Date(end.getFullYear(), end.getMonth(), end.getDate() - 1);
  return last > start ? last : null;
}

export function isInternalGoogleOrganizer(value: string): boolean {
  return /@(import|group)\.calendar\.google\.com$/i.test(value);
}

export function isRecurringEvent(event: Pick<Wire.CalendarEvent, "recurrence_rule" | "recurring_event_id">): boolean {
  return Boolean(event.recurrence_rule || event.recurring_event_id);
}

export function formatEventDateTime(iso: string, allDay: boolean, compact = false): string {
  if (allDay) return parseAllDayDate(iso.slice(0, 10)).toLocaleDateString(undefined, compact ? SHORT_DATE : LONG_DATE);
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return `${date.toLocaleDateString(undefined, compact ? SHORT_DATE : LONG_DATE)} ${date.toLocaleTimeString(undefined, TIME_ONLY)}`;
}

export function parseAttendees(json: string | null | undefined): ParsedAttendee[] {
  if (!json) return [];
  try {
    const parsed: unknown = JSON.parse(json);
    return Array.isArray(parsed) ? (parsed as ParsedAttendee[]) : [];
  } catch {
    return [];
  }
}

export function rsvpStatusProps(status: string | null | undefined): StatusProps | undefined {
  if (status === "accepted") return { kind: "done", label: say.rsvp.accepted };
  if (status === "declined") return { kind: "failed", label: say.rsvp.declined };
  if (status === "tentative") return { kind: "waiting", label: say.rsvp.tentativeStatus };
  return undefined;
}

const RSVP_BUTTON_LABEL: Record<RsvpChoice, string> = {
  accepted: say.rsvp.accept,
  tentative: say.rsvp.tentative,
  declined: say.rsvp.decline,
};

function safeJoinUrl(raw: string): string | null {
  try {
    const url = new URL(raw);
    return url.protocol === "https:" || url.protocol === "http:" ? raw : null;
  } catch {
    return null;
  }
}

export function EventScreen({ navigation, route }: Props) {
  const { id } = route.params;
  const { source } = useMailStore();
  const notices = useNotices();
  const { colors } = useTheme();

  const [event, setEvent] = useState<Wire.CalendarEvent | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [readOnly, setReadOnly] = useState(false);
  const [busy, setBusy] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const loadSeqRef = useRef(0);
  const calSeqRef = useRef(0);
  const deletedRef = useRef(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const load = useCallback(async () => {
    const seq = ++loadSeqRef.current;
    setLoadFailed(false);
    try {
      const fetched = await source.call("GetCalendarEvent", id);
      if (!mountedRef.current || seq !== loadSeqRef.current) return;
      setEvent(fetched);
    } catch (error) {
      if (!mountedRef.current || seq !== loadSeqRef.current) return;
      console.warn("[calendar] failed to load event", mailError(error).code);
      setLoadFailed(true);
    }
  }, [id, source]);

  useEffect(() => {
    void load();
    return subscribeCalendarChange(() => {
      if (!deletedRef.current) void load();
    });
  }, [load]);

  useEffect(() => {
    if (!event) return;
    const seq = ++calSeqRef.current;
    setReadOnly(false);
    source
      .call("ListAccountCalendars", event.account_id)
      .then((calendars) => {
        if (!mountedRef.current || seq !== calSeqRef.current) return;
        setReadOnly(isEventReadOnly(event, calendars));
      })
      .catch((error: unknown) => {
        console.warn("[calendar] failed to load calendars for event", mailError(error).code);
      });
  }, [event?.account_id, event?.google_calendar_id, source]);

  useEffect(
    () =>
      source.subscribe((incoming) => {
        if (incoming.kind !== "rsvpReply" || incoming.eventId !== id) return;
        if (incoming.state === "failed") notices.fail(say.rsvp.replyFailed(incoming.summary || say.untitled));
        else notices.say(say.rsvp.replyDrained);
      }),
    [id, notices, source],
  );

  const handleRsvp = useCallback(
    async (choice: RsvpChoice) => {
      if (!event || busy) return;
      const previous = event;
      setBusy(`rsvp:${choice}`);
      setEvent({ ...previous, rsvp_status: choice });
      try {
        const updated = await source.call("UpdateRsvp", previous.id, choice);
        notifyCalendarChange();
        if (!mountedRef.current) return;
        setEvent(updated);
        notices.say(say.rsvp.saved);
      } catch (error) {
        if (!mountedRef.current) return;
        if (mailError(error).code === "MAIL_RSVP_REPLY_QUEUED") {
          setEvent({ ...previous, rsvp_status: choice });
          notices.say(say.rsvp.queued(previous.summary || say.untitled));
        } else {
          setEvent(previous);
          notices.fail(say.errors.rsvp);
        }
      } finally {
        if (mountedRef.current) setBusy(null);
      }
    },
    [busy, event, notices, source],
  );

  const handleSnooze = useCallback(
    async (minutes: number) => {
      if (!event || busy) return;
      setBusy(`snooze:${minutes}`);
      try {
        await source.backend("SnoozeCalendarEvent", { event_id: event.id, minutes });
        if (!mountedRef.current) return;
        notices.say(say.snooze.done(minutes));
        navigation.goBack();
      } catch (error) {
        if (!mountedRef.current) return;
        console.warn("[calendar] failed to snooze reminder", mailError(error).code);
        notices.fail(say.errors.snooze);
        setBusy(null);
      }
    },
    [busy, event, navigation, notices, source],
  );

  const handleDuplicate = useCallback(async () => {
    if (!event || busy) return;
    setBusy("duplicate");
    try {
      await source.call("DuplicateCalendarEvent", event.id);
      notifyCalendarChange();
      if (!mountedRef.current) return;
      notices.say(say.done.duplicated);
      navigation.goBack();
    } catch (error) {
      if (!mountedRef.current) return;
      console.warn("[calendar] failed to duplicate event", mailError(error).code);
      notices.fail(say.errors.duplicate);
      setBusy(null);
    }
  }, [busy, event, navigation, notices, source]);

  const handleExportIcs = useCallback(async () => {
    if (!event || busy) return;
    setBusy("export");
    try {
      const calendarIds = event.google_calendar_id ? [event.google_calendar_id] : undefined;
      const ics = await source.call("ExportCalendarIcs", {
        account_id: event.account_id,
        calendar_ids: calendarIds,
        from_date: event.dtstart,
        to_date: event.dtstart,
      });
      if (!mountedRef.current) return;
      await Share.share({ message: ics, title: `${event.summary || "event"}.ics` });
      if (mountedRef.current) notices.say(say.done.exported);
    } catch (error) {
      if (!mountedRef.current) return;
      console.warn("[calendar] failed to export ICS", mailError(error).code);
      notices.fail(say.errors.export);
    } finally {
      if (mountedRef.current) setBusy(null);
    }
  }, [busy, event, notices, source]);

  const deleteWithScope = useCallback(
    async (scope: "single" | "all") => {
      if (!event || busy) return;
      setBusy("delete");
      try {
        await source.call("DeleteCalendarEvent", event.id, scope);
        deletedRef.current = true;
        notifyCalendarChange();
        if (!mountedRef.current) return;
        notices.say(say.done.deleted);
        navigation.goBack();
      } catch (error) {
        if (!mountedRef.current) return;
        console.warn("[calendar] failed to delete event", mailError(error).code);
        notices.fail(say.errors.delete);
        setBusy(null);
      }
    },
    [busy, event, navigation, notices, source],
  );

  const handleDelete = useCallback(() => {
    if (!event || busy) return;
    if (isRecurringEvent(event)) {
      Alert.alert(say.delete.recurringTitle, say.delete.recurringMessage, [
        { text: say.actions.cancel, style: "cancel" },
        { text: say.delete.single, style: "destructive", onPress: () => void deleteWithScope("single") },
        { text: say.delete.all, style: "destructive", onPress: () => void deleteWithScope("all") },
      ]);
      return;
    }
    Alert.alert(say.delete.title, say.delete.message, [
      { text: say.actions.cancel, style: "cancel" },
      { text: say.delete.confirm, style: "destructive", onPress: () => void deleteWithScope("single") },
    ]);
  }, [busy, deleteWithScope, event]);

  const handleEdit = useCallback(() => {
    if (!event || readOnly) return;
    if (isRecurringEvent(event)) {
      Alert.alert(say.edit.recurringTitle, say.edit.recurringMessage, [
        { text: say.actions.cancel, style: "cancel" },
        { text: say.edit.single, onPress: () => navigation.navigate("MailEventEdit", { id: event.id, scope: "single" }) },
        { text: say.edit.all, onPress: () => navigation.navigate("MailEventEdit", { id: event.id, scope: "all" }) },
      ]);
      return;
    }
    navigation.navigate("MailEventEdit", { id: event.id });
  }, [event, navigation, readOnly]);

  const openJoinLink = useCallback(
    async (raw: string) => {
      const url = safeJoinUrl(raw);
      if (!url) {
        notices.fail(say.errors.openLink);
        return;
      }
      try {
        await Linking.openURL(url);
      } catch {
        notices.fail(say.errors.openLink);
      }
    },
    [notices],
  );

  useEffect(() => {
    const title = event ? event.summary || say.untitled : say.title;
    if (!event) {
      navigation.setOptions({ title, ...headerActions([]) });
      return;
    }
    navigation.setOptions({ title, ...headerActions(readOnly ? [] : [{ icon: "edit", label: say.actions.edit, onPress: handleEdit }]) });
  }, [event, handleEdit, navigation, readOnly]);

  const attendees = useMemo(() => parseAttendees(event?.attendees_json), [event?.attendees_json]);

  if (!event) {
    return loadFailed ? (
      <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void load() }} />
    ) : (
      <Loading label={say.loading} />
    );
  }

  const endLabel = !event.dtend
    ? null
    : event.all_day
      ? (() => {
          const last = allDayLastDay(event.dtstart, event.dtend);
          return last ? last.toLocaleDateString(undefined, LONG_DATE) : null;
        })()
      : formatEventDateTime(event.dtend, false);

  const tags: { icon: IconName; label: string }[] = [];
  if (event.all_day) tags.push({ icon: "calendar", label: say.allDay });
  if (event.category) tags.push({ icon: "label", label: event.category });
  if (event.travel_time_minutes) tags.push({ icon: "clock", label: say.travelMinutes(event.travel_time_minutes) });
  if (event.event_type === "outOfOffice") tags.push({ icon: "info", label: say.outOfOffice });
  if (event.event_type === "focusTime") tags.push({ icon: "info", label: say.focusTime });
  if (readOnly) tags.push({ icon: "lock", label: say.readOnly });
  if (event.status && event.status !== "confirmed") tags.push({ icon: "info", label: event.status });

  const organizer = event.organizer && !isInternalGoogleOrganizer(event.organizer) ? event.organizer : null;

  return (
    <Screen testID="mail-event-screen">
      {loadFailed ? (
        <View style={styles.errorWrap}>
          <ErrorNote message={say.loadFailed} action={{ label: say.retry, onPress: () => void load() }} />
        </View>
      ) : null}

      <View style={styles.heading}>
        <Text variant="title">{event.summary || say.untitled}</Text>
        {tags.length > 0 ? (
          <View style={styles.tags}>
            {tags.map((tag) => (
              <View key={tag.label} style={[styles.tag, { backgroundColor: colors.control }]}>
                <Icon name={tag.icon} size={13} color="textSecondary" />
                <Text variant="caption" color="textSecondary">
                  {tag.label}
                </Text>
              </View>
            ))}
          </View>
        ) : null}
      </View>

      <RowGroup>
        <Row icon="calendar" title={say.fields.start} detail={formatEventDateTime(event.dtstart, event.all_day)} />
        {endLabel ? <Row icon="clock" title={say.fields.end} detail={endLabel} /> : null}
        {event.location ? <Row icon="pin" title={say.fields.location} detail={event.location} /> : null}
        {event.hangout_link ? (
          <Row
            testID="event-join-link"
            icon="link"
            title={say.fields.videoCall}
            detail={say.actions.joinCall}
            opens
            onPress={() => void openJoinLink(event.hangout_link!)}
          />
        ) : null}
        {organizer ? <Row icon="person" title={say.fields.organizer} detail={organizer} /> : null}
      </RowGroup>

      {event.description ? (
        <RowGroup title={say.fields.description}>
          <View style={styles.description}>
            <Text selectable>{event.description}</Text>
          </View>
        </RowGroup>
      ) : null}

      <RowGroup title={say.rsvp.title}>
        <View style={styles.rsvpRow}>
          {RSVP_CHOICES.map((choice) => (
            <Button
              key={choice}
              testID={`event-rsvp-${choice}`}
              label={RSVP_BUTTON_LABEL[choice]}
              kind={event.rsvp_status === choice ? "primary" : "secondary"}
              busy={busy === `rsvp:${choice}`}
              disabled={busy !== null}
              onPress={() => void handleRsvp(choice)}
            />
          ))}
        </View>
      </RowGroup>

      {attendees.length > 0 ? (
        <RowGroup title={say.attendees.title(attendees.length)}>
          {attendees.map((attendee, index) => {
            const name = attendee.displayName || attendee.email || say.attendees.unknown;
            const status = rsvpStatusProps(attendee.responseStatus);
            const detailParts: string[] = [];
            if (attendee.organizer) detailParts.push(say.attendees.organizer);
            if (attendee.displayName && attendee.email && attendee.email !== attendee.displayName) detailParts.push(attendee.email);
            return (
              <Row
                key={`${attendee.email ?? name}-${index}`}
                title={name}
                detail={detailParts.length > 0 ? detailParts.join(" - ") : undefined}
                leading={
                  <View style={[styles.avatar, { backgroundColor: colors.control }]}>
                    <Text variant="caption" color="link">
                      {name.slice(0, 1).toUpperCase()}
                    </Text>
                  </View>
                }
                status={status}
              />
            );
          })}
        </RowGroup>
      ) : null}

      <RowGroup title={say.snooze.title}>
        <Row testID="event-snooze-5" icon="snooze" title={say.snooze.fiveMin} disabled={busy !== null} onPress={() => void handleSnooze(5)} />
        <Row testID="event-snooze-60" icon="snooze" title={say.snooze.oneHour} disabled={busy !== null} onPress={() => void handleSnooze(60)} />
      </RowGroup>

      <RowGroup>
        <Row testID="event-export" icon="share" title={say.actions.exportIcs} disabled={busy !== null} onPress={() => void handleExportIcs()} />
        {!readOnly ? <>
          <Row testID="event-duplicate" icon="copy" title={say.actions.duplicate} disabled={busy !== null} onPress={() => void handleDuplicate()} />
          <Row testID="event-delete" icon="delete" title={say.actions.delete} destructive disabled={busy !== null} onPress={handleDelete} />
        </> : null}
      </RowGroup>
    </Screen>
  );
}

const styles = StyleSheet.create({
  errorWrap: { marginBottom: space.l },
  heading: { paddingHorizontal: space.l, paddingBottom: space.l, gap: space.s },
  tags: { flexDirection: "row", flexWrap: "wrap", gap: space.s },
  tag: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.xs,
    paddingHorizontal: space.s,
    paddingVertical: space.xs,
    borderRadius: radius.control,
  },
  description: { paddingHorizontal: space.l, paddingVertical: space.m },
  rsvpRow: { flexDirection: "row", flexWrap: "wrap", gap: space.s, paddingHorizontal: space.l, paddingVertical: space.m },
  avatar: { width: 28, height: 28, borderRadius: 14, alignItems: "center", justifyContent: "center" },
});
