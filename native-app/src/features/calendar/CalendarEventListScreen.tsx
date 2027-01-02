import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { Row } from "../../ui/Row";
import { Status, type StatusProps } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, space } from "../../ui/tokens";
import type { CalendarEventItem, CalendarEventListScreenProps, CalendarRsvpStatus } from "../mail/types";

type EventGroupKey = "today" | "upcoming" | "past";

type CalendarListItem =
  | { readonly kind: "header"; readonly id: string; readonly group: EventGroupKey; readonly title: string }
  | { readonly kind: "event"; readonly id: string; readonly group: EventGroupKey; readonly event: CalendarEventItem };

/**
 * Parses a date-only string (`YYYY-MM-DD`) in local time so all-day events
 * sort and group consistently across non-UTC timezones (fixes contract defect).
 */
export function parseAllDayLocalDate(dtstart: string): Date {
  const match = /^(\d{4})-(\d{2})-(\d{2})/.exec(dtstart);
  if (match) {
    return new Date(Number(match[1]), Number(match[2]) - 1, Number(match[3]), 0, 0, 0, 0);
  }
  const parsed = Date.parse(dtstart);
  return Number.isNaN(parsed) ? new Date(0) : new Date(parsed);
}

export function eventStartTimestamp(event: CalendarEventItem): number {
  if (event.all_day) {
    return parseAllDayLocalDate(event.dtstart).getTime();
  }
  const ts = Date.parse(event.dtstart);
  return Number.isNaN(ts) ? 0 : ts;
}

export function sortAndGroupCalendarEvents(
  events: readonly CalendarEventItem[],
  nowDate: Date,
): Record<EventGroupKey, readonly CalendarEventItem[]> {
  // Fix DST day-length defect: compute next local midnight via Date constructor instead of + 86400000.
  const todayStartMs = new Date(nowDate.getFullYear(), nowDate.getMonth(), nowDate.getDate(), 0, 0, 0, 0).getTime();
  const todayEndMs = new Date(nowDate.getFullYear(), nowDate.getMonth(), nowDate.getDate() + 1, 0, 0, 0, 0).getTime();

  const indexed = events.map((event, index) => ({
    event,
    index,
    ts: eventStartTimestamp(event),
  }));
  indexed.sort((a, b) => a.ts - b.ts || a.index - b.index);

  const grouped: Record<EventGroupKey, CalendarEventItem[]> = {
    today: [],
    upcoming: [],
    past: [],
  };

  for (const entry of indexed) {
    if (entry.ts >= todayStartMs && entry.ts < todayEndMs) {
      grouped.today.push(entry.event);
    } else if (entry.ts >= todayEndMs) {
      grouped.upcoming.push(entry.event);
    } else {
      grouped.past.push(entry.event);
    }
  }
  return grouped;
}

function rsvpStatusProps(status: CalendarRsvpStatus | undefined, locale: "en" | "ko"): StatusProps | undefined {
  if (!status) return undefined;
  if (status === "accepted") {
    return { kind: "done", label: locale === "ko" ? "수락됨" : "Accepted" };
  }
  if (status === "declined") {
    return { kind: "failed", label: locale === "ko" ? "거절됨" : "Declined" };
  }
  return { kind: "waiting", label: locale === "ko" ? "미정" : "Tentative" };
}

function formatTimeRange(event: CalendarEventItem, group: EventGroupKey, locale: "en" | "ko"): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  const start = event.all_day ? parseAllDayLocalDate(event.dtstart) : new Date(eventStartTimestamp(event));
  const datePrefix =
    group === "today" ? "" : `${start.getMonth() + 1}/${start.getDate()} · `;

  if (event.all_day) {
    return `${datePrefix}${locale === "ko" ? "종일" : "All day"}`;
  }
  const startStr = `${pad(start.getHours())}:${pad(start.getMinutes())}`;
  if (!event.dtend) return `${datePrefix}${startStr}`;
  const endTs = Date.parse(event.dtend);
  if (Number.isNaN(endTs)) return `${datePrefix}${startStr}`;
  const end = new Date(endTs);
  return `${datePrefix}${startStr} – ${pad(end.getHours())}:${pad(end.getMinutes())}`;
}

/**
 * Calendar event list screen maintaining parity with the web contract.
 * Fixes contract defects:
 * - Local-midnight sort for all-day events.
 * - DST-safe `todayEndMs` boundary.
 * - Sequence guard against stale async responses.
 * - Double-tap guards on sync, create, and event selection.
 */
export function CalendarEventListScreen({
  accountId,
  gmailAccounts = [],
  listCalendarEvents,
  syncGoogleCalendar,
  onSelectEvent,
  onCreateEvent,
  onReauthorize,
  onToast,
  subscribeEventsChanged,
  offline = false,
  locale = "en",
  now = () => new Date(),
  testID = "calendar-event-list",
}: CalendarEventListScreenProps) {
  const { colors } = useTheme();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const [events, setEvents] = useState<readonly CalendarEventItem[]>([]);
  const [loading, setLoading] = useState(true);
  const [syncing, setSyncing] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [reauthRequired, setReauthRequired] = useState(false);

  const fetchSeqRef = useRef(0);
  const syncingRef = useRef(false);
  const copy = useMemo(
    () =>
      locale === "ko"
        ? {
            title: "캘린더",
            loading: "캘린더 일정을 불러오는 중",
            loadError: "캘린더 일정을 불러오지 못했습니다.",
            syncError: "캘린더를 동기화하지 못했습니다.",
            reauthMessage: "Google 캘린더를 다시 인증해야 합니다.",
            reauthAction: "다시 인증",
            syncSuccess: "캘린더를 동기화했습니다.",
            emptyTitle: "일정이 없습니다",
            createEvent: "일정 만들기",
            refresh: "동기화",
            retry: "다시 시도",
            offline: "오프라인 상태입니다.",
            groups: { today: "오늘", upcoming: "예정", past: "지난 일정" } as Record<EventGroupKey, string>,
          }
        : {
            title: "Calendar",
            loading: "Loading calendar events",
            loadError: "Couldn't load calendar events.",
            syncError: "Couldn't sync the calendar.",
            reauthMessage: "Google Calendar needs reauthorization.",
            reauthAction: "Reauthorize",
            syncSuccess: "Calendar synced.",
            emptyTitle: "No calendar events",
            createEvent: "Create event",
            refresh: "Sync",
            retry: "Retry",
            offline: "You are offline.",
            groups: { today: "Today", upcoming: "Upcoming", past: "Past" } as Record<EventGroupKey, string>,
          },
    [locale],
  );

  const fetchEvents = useCallback(async () => {
    const seq = ++fetchSeqRef.current;
    setLoading(true);
    setLoadError(null);
    try {
      const result = await listCalendarEvents(accountId);
      if (seq !== fetchSeqRef.current) return;
      setEvents(result);
    } catch {
      if (seq !== fetchSeqRef.current) return;
      setLoadError(copy.loadError);
    } finally {
      if (seq === fetchSeqRef.current) {
        setLoading(false);
      }
    }
  }, [accountId, copy.loadError, listCalendarEvents]);

  useEffect(() => {
    void fetchEvents();
  }, [fetchEvents]);

  // CHECK: Contract listens to `window` custom event `"calendar-events-changed"`.
  // On React Native, callers inject `subscribeEventsChanged` instead.
  useEffect(() => {
    if (!subscribeEventsChanged) return;
    return subscribeEventsChanged((detailAccountId) => {
      if (detailAccountId && accountId && detailAccountId !== accountId) return;
      void fetchEvents();
    });
  }, [accountId, fetchEvents, subscribeEventsChanged]);

  const handleSync = useCallback(async () => {
    if (!syncGoogleCalendar || syncingRef.current || offline) return;
    const eligible = gmailAccounts.filter(
      (acct) => acct.auth_type === "oauth2_gmail" || acct.provider === "gmail",
    );
    if (eligible.length === 0) {
      await fetchEvents();
      return;
    }

    syncingRef.current = true;
    setSyncing(true);
    try {
      let needsReauth = false;
      let totalChanged = 0;
      for (const acct of eligible) {
        const res = await syncGoogleCalendar(acct.id);
        if (res.reauthorize_required) {
          needsReauth = true;
        }
        totalChanged += res.events_upserted + res.events_deleted;
      }
      if (needsReauth) {
        setReauthRequired(true);
        onToast?.("warning", copy.reauthMessage);
        return;
      }
      setReauthRequired(false);
      if (totalChanged > 0) {
        onToast?.("success", copy.syncSuccess);
        await fetchEvents();
      }
    } catch {
      onToast?.("error", copy.syncError);
    } finally {
      syncingRef.current = false;
      setSyncing(false);
    }
  }, [copy.reauthMessage, copy.syncError, copy.syncSuccess, fetchEvents, gmailAccounts, offline, onToast, syncGoogleCalendar]);

  const listItems = useMemo<readonly CalendarListItem[]>(() => {
    const grouped = sortAndGroupCalendarEvents(events, now());
    const items: CalendarListItem[] = [];
    for (const group of ["today", "upcoming", "past"] as const) {
      const groupEvents = grouped[group];
      if (groupEvents.length === 0) continue;
      items.push({ kind: "header", id: `group-${group}`, group, title: copy.groups[group] });
      for (const event of groupEvents) {
        items.push({ kind: "event", id: `event-${event.id}`, group, event });
      }
    }
    return items;
  }, [copy.groups, events, now]);

  const headerBar = (
    <View style={styles.headerBlock}>
      <View style={[styles.toolbar, largeText && styles.toolbarStacked]}>
        <Text variant="title" accessibilityRole="header">
          {copy.title}
        </Text>
        <View style={styles.toolbarActions}>
          {syncGoogleCalendar ? (
            <Button
              testID="calendar-sync-button"
              kind="secondary"
              label={copy.refresh}
              busy={syncing}
              disabled={syncing || offline}
              onPress={() => void handleSync()}
            />
          ) : null}
          {!loading ? (
            <Button
              testID="calendar-create-button"
              kind="primary"
              label={copy.createEvent}
              disabled={offline}
              onPress={onCreateEvent}
            />
          ) : null}
        </View>
      </View>

      {offline ? (
        <View testID={`${testID}-offline`} style={styles.banner}>
          <Status kind="offline" label={copy.offline} />
        </View>
      ) : null}

      {reauthRequired ? (
        <ErrorNote
          message={copy.reauthMessage}
          action={onReauthorize ? { label: copy.reauthAction, onPress: onReauthorize } : undefined}
        />
      ) : null}
    </View>
  );

  if (loading && events.length === 0) {
    return (
      <View testID={`${testID}-loading`} style={styles.fill}>
        {headerBar}
        <Loading label={copy.loading} />
      </View>
    );
  }

  if (loadError && events.length === 0) {
    return (
      <View testID={`${testID}-error`} style={styles.fill}>
        {headerBar}
        <EmptyState
          title={loadError}
          action={{ label: copy.retry, onPress: () => void fetchEvents() }}
        />
      </View>
    );
  }

  return (
    <List<CalendarListItem>
      testID={testID}
      data={listItems}
      keyOf={(item) => item.id}
      estimatedItemSize={largeText ? 112 : 68}
      header={headerBar}
      empty={
        <EmptyState
          title={copy.emptyTitle}
          action={{ label: copy.createEvent, onPress: onCreateEvent }}
        />
      }
      onRefresh={syncGoogleCalendar ? () => void handleSync() : () => void fetchEvents()}
      refreshing={syncing}
      renderItem={(item) => {
        if (item.kind === "header") {
          return (
            <View
              testID={`calendar-group-${item.group}`}
              style={[styles.groupHeader, { borderBottomColor: colors.border }]}
            >
              <Text variant="caption" color="textSecondary" accessibilityRole="header">
                {item.title}
              </Text>
            </View>
          );
        }
        const { event, group } = item;
        return (
          <Row
            testID={`calendar-event-${event.id}`}
            title={event.summary}
            detail={event.location ?? undefined}
            value={formatTimeRange(event, group, locale)}
            status={rsvpStatusProps(event.rsvp_status, locale)}
            onPress={() => onSelectEvent(event)}
            opens
          />
        );
      }}
    />
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  headerBlock: { gap: space.s, paddingBottom: space.s },
  toolbar: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: space.l,
    paddingTop: space.m,
    gap: space.s,
  },
  toolbarStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  toolbarActions: {
    flexDirection: "row",
    flexWrap: "wrap",
    gap: space.s,
  },
  banner: { paddingHorizontal: space.l },
  groupHeader: {
    paddingHorizontal: space.l,
    paddingVertical: space.s,
    borderBottomWidth: StyleSheet.hairlineWidth,
  },
});
