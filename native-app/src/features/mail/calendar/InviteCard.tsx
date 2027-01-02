import { useNavigation } from "@react-navigation/native";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button, ErrorNote, Loading, Row, RowGroup, space } from "../../../ui";
import { mailError, useMailStore, type Wire } from "../data";
import type { MailNavigation } from "../lists/params";
import { useNotices } from "../reader/Notices";
import {
  allDayLastDay,
  formatEventDateTime,
  isInternalGoogleOrganizer,
  RSVP_CHOICES,
  type RsvpChoice,
  rsvpStatusProps,
} from "./EventScreen";
import { eventWords as say } from "./eventWords";
import { notifyCalendarChange } from "./model";

export type InviteCardProps = {
  email: Wire.Email;
  attachments: readonly Wire.Attachment[];
};

const CALENDAR_INVITE_PATTERN = /BEGIN:(VCALENDAR|VEVENT)/i;
const ICS_MIME_PATTERN = /^(text\/calendar|application\/ics)$/i;

export function hasCalendarInvite(email: Pick<Wire.Email, "body_text" | "body_html">, attachments: readonly Wire.Attachment[]): boolean {
  if (CALENDAR_INVITE_PATTERN.test(email.body_text ?? "") || CALENDAR_INVITE_PATTERN.test(email.body_html ?? "")) return true;
  return attachments.some(
    (attachment) => ICS_MIME_PATTERN.test(attachment.mime_type) || /\.ics$/i.test(attachment.filename ?? ""),
  );
}

function formatInviteTime(event: Wire.CalendarEvent): string {
  const start = formatEventDateTime(event.dtstart, event.all_day, true);
  if (!event.dtend) return start;
  if (event.all_day) {
    const last = allDayLastDay(event.dtstart, event.dtend);
    return last ? `${start} - ${last.toLocaleDateString(undefined, { weekday: "short", year: "numeric", month: "short", day: "numeric" })}` : start;
  }
  return `${start} - ${formatEventDateTime(event.dtend, false, true)}`;
}

const RSVP_LABEL: Record<RsvpChoice, string> = {
  accepted: say.rsvp.accept,
  tentative: say.rsvp.tentative,
  declined: say.rsvp.decline,
};

export function InviteCard({ email, attachments }: InviteCardProps) {
  const { source } = useMailStore();
  const notices = useNotices();
  const navigation = useNavigation<MailNavigation>();

  const hasInvite = useMemo(() => hasCalendarInvite(email, attachments), [attachments, email]);
  const [event, setEvent] = useState<Wire.CalendarEvent | null>(null);
  const [conflicts, setConflicts] = useState<readonly Wire.CalendarEvent[]>([]);
  const [loading, setLoading] = useState(false);
  const [loadFailed, setLoadFailed] = useState(false);
  const [loadingRsvp, setLoadingRsvp] = useState<RsvpChoice | null>(null);

  const mountedRef = useRef(true);
  const importSeqRef = useRef(0);
  const conflictSeqRef = useRef(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const loadInvite = useCallback(async () => {
    const seq = ++importSeqRef.current;
    setLoading(true);
    setLoadFailed(false);
    setConflicts([]);
    try {
      const imported = await source.call(
        "AutoImportCalendarEvents",
        email.account_id,
        email.id,
        email.body_html ?? "",
        email.body_text ?? "",
      );
      if (!mountedRef.current || seq !== importSeqRef.current) return;
      setEvent(imported[0] ?? null);
    } catch (error) {
      if (!mountedRef.current || seq !== importSeqRef.current) return;
      console.warn("[calendar] failed to import invite", mailError(error).code);
      setEvent(null);
      setLoadFailed(true);
    } finally {
      if (mountedRef.current && seq === importSeqRef.current) setLoading(false);
    }
  }, [email.account_id, email.body_html, email.body_text, email.id, source]);

  useEffect(() => {
    if (!hasInvite) {
      setEvent(null);
      setConflicts([]);
      setLoadFailed(false);
      return;
    }
    void loadInvite();
  }, [hasInvite, loadInvite]);

  useEffect(() => {
    if (!event || event.all_day || !event.dtstart || !event.dtend) {
      setConflicts([]);
      return;
    }
    const seq = ++conflictSeqRef.current;
    source
      .call("CheckEventConflict", event.account_id, event.dtstart, event.dtend, event.id)
      .then((found) => {
        if (!mountedRef.current || seq !== conflictSeqRef.current) return;
        setConflicts(found);
      })
      .catch((error: unknown) => {
        console.warn("[calendar] failed to check invite conflicts", mailError(error).code);
      });
  }, [event?.account_id, event?.all_day, event?.dtend, event?.dtstart, event?.id, source]);

  const handleRsvp = useCallback(
    async (choice: RsvpChoice) => {
      if (!event || loadingRsvp) return;
      const previous = event;
      setLoadingRsvp(choice);
      setEvent({ ...previous, rsvp_status: choice });
      try {
        const updated = await source.call("UpdateRsvp", previous.id, choice);
        notifyCalendarChange();
        if (!mountedRef.current) return;
        setEvent(updated);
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
        if (mountedRef.current) setLoadingRsvp(null);
      }
    },
    [event, loadingRsvp, notices, source],
  );

  if (!hasInvite) return null;

  if (!event) {
    return (
      <RowGroup>
        <Row testID="invite-detected" icon="calendar" title={say.invite.detected} />
        {loading ? <Loading inline label={say.invite.loading} /> : null}
        {!loading && loadFailed ? (
          <View style={styles.error}>
            <ErrorNote message={say.invite.loadFailed} action={{ label: say.retry, onPress: () => void loadInvite() }} />
          </View>
        ) : null}
      </RowGroup>
    );
  }

  const status = rsvpStatusProps(event.rsvp_status);
  const organizer = event.organizer && !isInternalGoogleOrganizer(event.organizer) ? event.organizer : null;
  const conflictDetail = conflicts.map((item) => item.summary || say.untitled).join(", ");

  return (
    <RowGroup>
      <Row
        testID="invite-open"
        icon="calendar"
        title={event.summary || say.untitled}
        detail={formatInviteTime(event)}
        status={status}
        value={!status && event.rsvp_status ? event.rsvp_status : undefined}
        opens
        onPress={() => navigation.navigate("MailEvent", { id: event.id })}
      />
      {event.location ? <Row icon="pin" title={event.location} /> : null}
      {organizer ? <Row icon="person" title={organizer} /> : null}
      {conflicts.length > 0 ? (
        <Row testID="invite-conflicts" icon="alert" title={say.invite.conflicts(conflicts.length)} detail={conflictDetail} />
      ) : null}
      <View style={styles.actions}>
        {RSVP_CHOICES.map((choice) => (
          <Button
            key={choice}
            testID={`invite-rsvp-${choice}`}
            label={RSVP_LABEL[choice]}
            kind={event.rsvp_status === choice ? "primary" : "secondary"}
            busy={loadingRsvp === choice}
            disabled={loadingRsvp !== null}
            onPress={() => void handleRsvp(choice)}
          />
        ))}
      </View>
    </RowGroup>
  );
}

const styles = StyleSheet.create({
  error: { paddingVertical: space.s },
  actions: { flexDirection: "row", flexWrap: "wrap", gap: space.s, paddingHorizontal: space.l, paddingVertical: space.m },
});
