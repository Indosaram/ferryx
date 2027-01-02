import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { PanResponder, RefreshControl, ScrollView, StyleSheet, useWindowDimensions, View } from "react-native";

import { isCalendarReadOnly } from "../../../../../ui/src/mail/app/components/calendar/eventReadOnly";
import {
  Button,
  CONTENT_WIDTH,
  EmptyState,
  ErrorNote,
  headerActions,
  Icon,
  IconButton,
  LARGE_TEXT,
  List,
  Loading,
  type MenuAction,
  radius,
  Row,
  space,
  Text,
  TOUCH,
  Touch,
  useSearchField,
  useTheme,
} from "../../../ui";
import { mailError } from "../data/errors";
import { useAccounts, useMailStore } from "../data/MailProvider";
import type * as Wire from "../data/wire";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { deviceTimeZone } from "./form";
import {
  addDays,
  addMonths,
  type AgendaGroup,
  agendaGroupOf,
  type CalendarView,
  dayKey,
  dayTimeline,
  eventColor,
  eventDayKeys,
  eventsForDay,
  formatEventTime,
  formatPeriodTitle,
  isSameDay,
  monthGrid,
  parseDayKey,
  parseWeekStart,
  parseWorkingHour,
  sortEventsByStart,
  subscribeCalendarChange,
  timeZoneChoices,
  timeZoneLabel,
  weekdayIndices,
  zonedDayKey,
  type WeekStart,
} from "./model";
import { calendarWords as say } from "./words";

type Props = NativeStackScreenProps<MailParams, "MailCalendar">;

type AgendaRow =
  | { kind: "header"; group: AgendaGroup; key: string }
  | { kind: "event"; event: Wire.CalendarEvent; group: AgendaGroup; key: string };

type CacheEntry = {
  at: number;
  events: Wire.CalendarEvent[];
  calendars: Wire.GoogleCalendarEntry[];
  categories: Wire.CalendarCategory[];
};

const CACHE_TTL_MS = 5 * 60_000;
const HOUR_HEIGHT = 64;
const SWIPE_THRESHOLD = 50;
const VIEWS: readonly CalendarView[] = ["month", "day", "agenda", "year"];

export function CalendarScreen({ navigation }: Props) {
  const { source } = useMailStore();
  const { value: accounts } = useAccounts();
  const notices = useNotices();
  const { colors } = useTheme();
  const searchField = useSearchField();
  const { fontScale } = useWindowDimensions();

  const localZone = useMemo(() => deviceTimeZone(), []);
  const [view, setView] = useState<CalendarView>("month");
  const [date, setDate] = useState(() => new Date());
  const [now, setNow] = useState(() => new Date());
  const [timeZone, setTimeZone] = useState(localZone);
  const todayKey = zonedDayKey(now.getTime(), timeZone);
  const today = useMemo(() => parseDayKey(todayKey), [todayKey]);

  const [events, setEvents] = useState<Wire.CalendarEvent[]>([]);
  const [calendars, setCalendars] = useState<Wire.GoogleCalendarEntry[]>([]);
  const [categories, setCategories] = useState<Wire.CalendarCategory[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadFailed, setLoadFailed] = useState(false);
  const [syncing, setSyncing] = useState(false);
  const [reauthRequired, setReauthRequired] = useState(false);

  const [weekStart, setWeekStart] = useState<WeekStart>(0);
  const [hideWeekends, setHideWeekends] = useState(false);
  const [workStart, setWorkStart] = useState(9);
  const [workEnd, setWorkEnd] = useState(18);

  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState<Wire.CalendarEvent[]>([]);
  const [searching, setSearching] = useState(false);
  const [searchFailed, setSearchFailed] = useState(false);

  const mountedRef = useRef(true);
  const fetchSeqRef = useRef(0);
  const searchSeqRef = useRef(0);
  const syncingRef = useRef(false);
  const cacheRef = useRef(new Map<string, CacheEntry>());
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (searchTimerRef.current) clearTimeout(searchTimerRef.current);
    };
  }, []);

  // For the line at the current time, and for the day that is today.
  useEffect(() => {
    const id = setInterval(() => setNow(new Date()), 60_000);
    return () => clearInterval(id);
  }, []);

  const loadPrefs = useCallback(async () => {
    try {
      const [hw, ws, whs, whe] = await Promise.all([
        source.call("GetAppSetting", "calendar.hide_weekends"),
        source.call("GetAppSetting", "calendar.week_start"),
        source.call("GetAppSetting", "calendar.working_hours_start"),
        source.call("GetAppSetting", "calendar.working_hours_end"),
      ]);
      if (!mountedRef.current) return;
      setHideWeekends(hw === "true");
      setWeekStart(parseWeekStart(ws));
      setWorkStart(parseWorkingHour(whs, 9));
      setWorkEnd(parseWorkingHour(whe, 18));
    } catch (error) {
      console.warn("[mail] calendar settings were not read", mailError(error).code);
    }
  }, [source]);

  useEffect(() => {
    void loadPrefs();
  }, [loadPrefs]);

  const windowBounds = useMemo(() => {
    if (view === "year") {
      const y = date.getFullYear();
      return { from: `${y}-01-01`, to: `${y}-12-31`, bucket: `y${y}` };
    }
    return {
      from: dayKey(addDays(date, -45)),
      to: dayKey(addDays(date, 45)),
      bucket: `m${date.getFullYear()}-${date.getMonth()}`,
    };
  }, [date, view]);

  const fetchCalendarData = useCallback(
    async (bypassCache = false) => {
      const seq = ++fetchSeqRef.current;
      const list = accounts ?? [];
      if (list.length === 0) {
        setEvents([]);
        setCalendars([]);
        setCategories([]);
        setLoadFailed(false);
        setLoading(false);
        return;
      }
      if (bypassCache) cacheRef.current.clear();
      setLoading(true);
      setLoadFailed(false);

      const results = await Promise.allSettled(
        list.map(async (acc) => {
          const key = `${acc.id}_${windowBounds.bucket}`;
          const cached = cacheRef.current.get(key);
          const ts = Date.now();
          if (!bypassCache && cached && ts - cached.at < CACHE_TTL_MS) return cached;
          const [evs, cals, cats] = await Promise.all([
            source.call("ListCalendarEvents", acc.id, windowBounds.from, windowBounds.to),
            source.call("ListAccountCalendars", acc.id),
            source.call("ListCalendarCategories", acc.id),
          ]);
          const entry: CacheEntry = { at: ts, events: evs, calendars: cals, categories: cats };
          cacheRef.current.set(key, entry);
          return entry;
        }),
      );

      if (!mountedRef.current || seq !== fetchSeqRef.current) return;

      const allEvents: Wire.CalendarEvent[] = [];
      const allCalendars: Wire.GoogleCalendarEntry[] = [];
      const allCategories: Wire.CalendarCategory[] = [];
      let failedCount = 0;

      for (const item of results) {
        if (item.status === "fulfilled") {
          allEvents.push(...item.value.events);
          allCalendars.push(...item.value.calendars);
          allCategories.push(...item.value.categories);
        } else {
          console.warn("[mail] calendar data was not read", mailError(item.reason).code);
          failedCount += 1;
        }
      }

      setEvents(sortEventsByStart(allEvents));
      setCalendars(allCalendars);
      setCategories(allCategories);
      setLoadFailed(failedCount > 0);
      setLoading(false);
    },
    [accounts, source, windowBounds],
  );

  useEffect(() => {
    void fetchCalendarData(false);
  }, [fetchCalendarData]);

  useEffect(() => {
    const unsubBus = subscribeCalendarChange(() => {
      void loadPrefs();
      void fetchCalendarData(true);
    });
    const unsubEngine = source.subscribe((event) => {
      if (event.kind === "calendarAutoDeclined") {
        notices.say(say.notices.autoDeclined(event.count));
        void fetchCalendarData(true);
      } else if (event.kind === "rsvpReply") {
        if (event.state === "failed") notices.fail(say.notices.rsvpFailed(event.summary));
        else notices.say(say.notices.rsvpDrained);
      } else if (event.kind === "accountsChanged") {
        void fetchCalendarData(true);
      }
    });
    return () => {
      unsubBus();
      unsubEngine();
    };
  }, [fetchCalendarData, loadPrefs, notices, source]);

  const handleRefresh = useCallback(async () => {
    if (syncingRef.current) return;
    const list = accounts ?? [];
    if (list.length === 0) {
      await fetchCalendarData(true);
      return;
    }
    syncingRef.current = true;
    setSyncing(true);
    try {
      const settled = await Promise.allSettled(list.map((acc) => source.call("SyncAccountCalendar", acc.id)));
      if (!mountedRef.current) return;
      let changed = 0;
      let needsReauth = false;
      for (const item of settled) {
        if (item.status === "fulfilled") {
          if (item.value.reauthorize_required) needsReauth = true;
          else changed += item.value.events_upserted + item.value.events_deleted;
        } else {
          console.warn("[mail] calendar sync failed", mailError(item.reason).code);
          notices.fail(say.errors.sync);
        }
      }
      setReauthRequired(needsReauth);
      if (needsReauth) {
        notices.fail(say.errors.reauth);
      } else {
        if (changed > 0) notices.say(say.notices.synced(changed));
        await fetchCalendarData(true);
      }
    } finally {
      syncingRef.current = false;
      if (mountedRef.current) setSyncing(false);
    }
  }, [accounts, fetchCalendarData, notices, source]);

  const runSearch = useCallback(
    async (query: string) => {
      const seq = ++searchSeqRef.current;
      const list = accounts ?? [];
      if (list.length === 0) {
        setSearchResults([]);
        setSearching(false);
        setSearchFailed(false);
        return;
      }
      setSearching(true);
      setSearchFailed(false);
      const settled = await Promise.allSettled(list.map((acc) => source.call("SearchCalendarEvents", acc.id, query, 50)));
      if (!mountedRef.current || seq !== searchSeqRef.current) return;

      const found: Wire.CalendarEvent[] = [];
      let anyFailed = false;
      for (const item of settled) {
        if (item.status === "fulfilled") found.push(...item.value);
        else anyFailed = true;
      }
      setSearchResults(anyFailed && found.length === 0 ? [] : sortEventsByStart(found));
      setSearchFailed(anyFailed && found.length === 0);
      setSearching(false);
    },
    [accounts, source],
  );

  const onSearchChange = useCallback(
    (text: string) => {
      setSearchQuery(text);
      if (searchTimerRef.current) clearTimeout(searchTimerRef.current);
      const trimmed = text.trim();
      if (!trimmed) {
        searchSeqRef.current += 1;
        setSearchResults([]);
        setSearching(false);
        setSearchFailed(false);
        return;
      }
      setSearching(true);
      searchTimerRef.current = setTimeout(() => void runSearch(trimmed), 200);
    },
    [runSearch],
  );

  const stepPeriod = useCallback(
    (delta: -1 | 1) => {
      setDate((prev) => {
        if (view === "day") return addDays(prev, delta);
        if (view === "year") return new Date(prev.getFullYear() + delta, prev.getMonth(), 1);
        return addMonths(prev, delta);
      });
    },
    [view],
  );

  const openEvent = useCallback((id: string) => navigation.navigate("MailEvent", { id }), [navigation]);

  const createEventAt = useCallback(
    (start: Date) => navigation.navigate("MailEventEdit", { start: start.toISOString() }),
    [navigation],
  );

  const openNewDefault = useCallback(() => {
    createEventAt(new Date(date.getFullYear(), date.getMonth(), date.getDate(), 9));
  }, [createEventAt, date]);

  const zones = useMemo(() => timeZoneChoices(localZone), [localZone]);

  useLayoutEffect(() => {
    const menu: MenuAction[] = [
      { label: say.settings, icon: "settings", onSelect: () => navigation.navigate("MailCalendarSettings") },
      { label: say.refresh, icon: "refresh", onSelect: () => void handleRefresh() },
      ...zones.map((z) => ({
        label: z.label,
        icon: "globe" as const,
        selected: timeZone === z.id,
        onSelect: () => setTimeZone(z.id),
      })),
    ];

    navigation.setOptions({
      title: formatPeriodTitle(date, view),
      ...searchField(say.search, onSearchChange),
      ...headerActions([
        { icon: "add", label: say.newEvent, onPress: openNewDefault },
        { icon: "more", label: say.more, menu },
      ]),
    });
  }, [date, handleRefresh, navigation, onSearchChange, openNewDefault, searchField, timeZone, view, zones]);

  const swipeResponder = useMemo(
    () =>
      PanResponder.create({
        onMoveShouldSetPanResponder: (_e, g) => Math.abs(g.dx) > 15 && Math.abs(g.dx) > Math.abs(g.dy) * 1.5,
        onPanResponderRelease: (_e, g) => {
          if (g.dx < -SWIPE_THRESHOLD) stepPeriod(1);
          else if (g.dx > SWIPE_THRESHOLD) stepPeriod(-1);
        },
      }),
    [stepPeriod],
  );

  const daysWithEvents = useMemo(() => eventDayKeys(events, timeZone), [events, timeZone]);
  const selectedDayEvents = useMemo(() => eventsForDay(events, date, timeZone), [events, date, timeZone]);
  const selectedAgendaItems = useMemo(
    () => [...selectedDayEvents.allDay, ...selectedDayEvents.timed.map((t) => t.event)],
    [selectedDayEvents],
  );

  const agendaRows = useMemo<AgendaRow[]>(() => {
    const groups: Record<AgendaGroup, Wire.CalendarEvent[]> = { today: [], upcoming: [], past: [] };
    for (const ev of events) {
      groups[agendaGroupOf(ev, today, timeZone)].push(ev);
    }
    const order: AgendaGroup[] = ["today", "upcoming", "past"];
    const rows: AgendaRow[] = [];
    for (const group of order) {
      const items = groups[group];
      if (items.length === 0) continue;
      rows.push({ kind: "header", group, key: `h-${group}` });
      for (const ev of items) {
        rows.push({ kind: "event", event: ev, group, key: ev.id });
      }
    }
    return rows;
  }, [events, today, timeZone]);

  const renderEventRow = useCallback(
    (ev: Wire.CalendarEvent, includeDate: boolean, onPress?: () => void) => {
      const tint = eventColor(ev, categories, colors.primary);
      const readOnly = isCalendarReadOnly(ev.google_calendar_id, calendars);
      const timeText = formatEventTime(ev, timeZone, includeDate);
      const detailParts = [timeText, ev.location].filter(Boolean);
      if (ev.event_type === "outOfOffice") detailParts.push(say.outOfOffice);
      else if (ev.event_type === "focusTime") detailParts.push(say.focusTime);
      return (
        <Row
          testID={`cal-event-${ev.id}`}
          title={ev.summary || say.untitled}
          detail={detailParts.join(" · ") || undefined}
          leading={<View style={[styles.swatch, { backgroundColor: tint }]} />}
          value={readOnly ? say.readOnly : undefined}
          opens
          onPress={onPress ?? (() => openEvent(ev.id))}
        />
      );
    },
    [calendars, categories, colors.primary, openEvent, timeZone],
  );

  const trimmedSearch = searchQuery.trim();
  const hasAccounts = (accounts?.length ?? 0) > 0;

  if (trimmedSearch) {
    return (
      <View testID="cal-search-view" style={styles.fill}>
        {searchFailed ? (
          <View style={styles.padTop}>
            <ErrorNote message={say.errors.search} action={{ label: say.retry, onPress: () => void runSearch(trimmedSearch) }} />
          </View>
        ) : searching && searchResults.length === 0 ? (
          <Loading label={say.loading.search} />
        ) : (
          <List
            testID="cal-search-list"
            data={searchResults}
            keyOf={(ev) => ev.id}
            estimatedItemSize={64}
            renderItem={(ev) =>
              renderEventRow(ev, true, () => {
                const target = ev.all_day ? parseDayKey(ev.dtstart.slice(0, 10)) : new Date(ev.dtstart);
                if (!Number.isNaN(target.getTime())) setDate(target);
                openEvent(ev.id);
              })
            }
            empty={<EmptyState title={say.empty.noMatches} />}
          />
        )}
      </View>
    );
  }

  if (accounts !== null && !hasAccounts) {
    return <EmptyState title={say.title} message={say.empty.noAccounts} />;
  }

  const toolbar = (
    <View style={[styles.toolbarWrap, { borderBottomColor: colors.border }]}>
      <View style={styles.toolbarRow}>
        <Button testID="cal-today" kind="plain" label={say.today} onPress={() => setDate(today)} />
        <View style={styles.navArrows}>
          <IconButton testID="cal-prev" icon="back" label={say.previous} onPress={() => stepPeriod(-1)} />
          <IconButton testID="cal-next" icon="chevron" label={say.next} onPress={() => stepPeriod(1)} />
        </View>
        <IconButton testID="cal-calendars" icon="filter" label={say.calendars} onPress={() => navigation.navigate("MailCalendars")} />
      </View>
      <View style={styles.viewBar}>
        {VIEWS.map((v) => {
          const active = view === v;
          return (
            <Touch
              key={v}
              testID={`cal-view-${v}`}
              accessibilityRole="tab"
              accessibilityState={{ selected: active }}
              onPress={() => setView(v)}
              style={[styles.viewTab, active && { backgroundColor: colors.control }]}
            >
              <Text variant="secondary" color={active ? "text" : "textSecondary"}>
                {say.views[v]}
              </Text>
            </Touch>
          );
        })}
      </View>
      {timeZone !== localZone ? (
        <View style={styles.tzBanner}>
          <Icon name="globe" size={14} color="textSecondary" />
          <Text variant="caption" color="textSecondary">
            {timeZoneLabel(timeZone, date)}
          </Text>
        </View>
      ) : null}
    </View>
  );

  const banners = (
    <View style={styles.banners}>
      {reauthRequired ? <ErrorNote message={say.errors.reauth} /> : null}
      {loadFailed ? (
        <ErrorNote message={say.errors.load} action={{ label: say.retry, onPress: () => void fetchCalendarData(true) }} />
      ) : null}
    </View>
  );

  if (loading && events.length === 0 && calendars.length === 0) {
    return (
      <View style={styles.fill}>
        {toolbar}
        <Loading label={say.loading.events} />
      </View>
    );
  }

  if (view === "agenda") {
    return (
      <View testID="cal-screen" style={styles.fill}>
        {toolbar}
        <List
          testID="cal-agenda-list"
          data={agendaRows}
          keyOf={(row) => row.key}
          typeOf={(row) => row.kind}
          estimatedItemSize={64}
          header={banners}
          onRefresh={() => void handleRefresh()}
          refreshing={syncing}
          renderItem={(row) =>
            row.kind === "header" ? (
              <Text variant="caption" color="textSecondary" accessibilityRole="header" style={styles.groupHeader}>
                {say.groups[row.group]}
              </Text>
            ) : (
              renderEventRow(row.event, row.group !== "today")
            )
          }
          empty={
            loadFailed ? undefined : (
              <EmptyState title={say.empty.noEvents} action={{ label: say.newEvent, onPress: openNewDefault }} />
            )
          }
        />
      </View>
    );
  }

  if (view === "year") {
    const year = date.getFullYear();
    const columns = fontScale >= LARGE_TEXT ? 1 : 2;
    const rows: number[][] = [];
    for (let m = 0; m < 12; m += columns) {
      rows.push(columns === 2 ? [m, m + 1] : [m]);
    }
    const dayCols = weekdayIndices(weekStart, false);
    return (
      <View testID="cal-screen" style={styles.fill}>
        {toolbar}
        <List
          testID="cal-year-list"
          data={rows}
          keyOf={(pair) => `${year}-${pair[0] ?? 0}`}
          estimatedItemSize={210}
          header={banners}
          onRefresh={() => void handleRefresh()}
          refreshing={syncing}
          renderItem={(pair) => (
            <View style={styles.yearRow}>
              {pair.map((month) => {
                const weeks = monthGrid(year, month, weekStart, today, false);
                return (
                  <View key={month} style={styles.miniMonth}>
                    <Text variant="headline" style={styles.miniTitle}>
                      {say.months[month] ?? ""}
                    </Text>
                    <View style={styles.weekRow}>
                      {dayCols.map((d) => (
                        <Text key={d} variant="caption" color="textSecondary" style={styles.miniCellText}>
                          {say.weekdaysNarrow[d] ?? ""}
                        </Text>
                      ))}
                    </View>
                    {weeks.map((week, wi) => (
                      <View key={wi} style={styles.weekRow}>
                        {week.map((cell) => {
                          if (!cell.inMonth) return <View key={cell.key} style={styles.miniCell} />;
                          const hasEv = daysWithEvents.has(cell.key);
                          return (
                            <Touch
                              key={cell.key}
                              testID={`cal-year-day-${cell.key}`}
                              onPress={() => {
                                setDate(cell.date);
                                setView("month");
                              }}
                              style={[
                                styles.miniCell,
                                cell.isToday && { backgroundColor: colors.primary },
                              ]}
                            >
                              <Text variant="caption" color={cell.isToday ? "onPrimary" : "text"}>
                                {cell.date.getDate()}
                              </Text>
                              {hasEv && !cell.isToday ? <View style={[styles.tinyDot, { backgroundColor: colors.primary }]} /> : null}
                            </Touch>
                          );
                        })}
                      </View>
                    ))}
                  </View>
                );
              })}
            </View>
          )}
        />
      </View>
    );
  }

  if (view === "day") {
    const timeline = dayTimeline(date, timeZone);
    const showNow = isSameDay(date, today);
    const nowMinutes = (now.getTime() - timeline.startMs) / 60_000;
    const nowTop = (nowMinutes / 60) * HOUR_HEIGHT;

    return (
      <View testID="cal-screen" style={styles.fill} {...swipeResponder.panHandlers}>
        {toolbar}
        {banners}
        {selectedDayEvents.allDay.length > 0 ? (
          <View style={[styles.allDayStrip, { borderBottomColor: colors.border }]}>
            {selectedDayEvents.allDay.map((ev) => (
              <Touch
                key={ev.id}
                testID={`cal-day-allday-${ev.id}`}
                onPress={() => openEvent(ev.id)}
                style={[styles.allDayChip, { backgroundColor: eventColor(ev, categories, colors.primary) }]}
              >
                <Text variant="caption" color="onPrimary" numberOfLines={1}>
                  {ev.summary || say.untitled}
                </Text>
              </Touch>
            ))}
          </View>
        ) : null}
        <ScrollView
          testID="cal-day-scroll"
          style={styles.fill}
          contentContainerStyle={styles.dayContent}
          refreshControl={
            <RefreshControl
              refreshing={syncing}
              onRefresh={() => void handleRefresh()}
              tintColor={colors.textSecondary}
              colors={[colors.link]}
              progressBackgroundColor={colors.raised}
            />
          }
        >
          <View style={[styles.timelineWrap, { height: timeline.hours.length * HOUR_HEIGHT }]}>
            {timeline.hours.map((slot) => {
              const outsideWork = slot.hour < workStart || slot.hour >= workEnd;
              return (
                <Touch
                  key={slot.offsetMinutes}
                  testID={`cal-hour-${slot.offsetMinutes}`}
                  onPress={() => createEventAt(new Date(slot.ms))}
                  style={[
                    styles.hourRow,
                    { borderBottomColor: colors.border, backgroundColor: outsideWork ? colors.surface : colors.screen },
                  ]}
                >
                  <Text variant="caption" color="textSecondary" style={styles.hourLabel}>
                    {slot.label}
                  </Text>
                  <View style={styles.hourTrack} />
                </Touch>
              );
            })}

            {selectedDayEvents.timed.map((slot) => {
              const top = (slot.startMinute / 60) * HOUR_HEIGHT;
              const height = Math.max(28, ((slot.endMinute - slot.startMinute) / 60) * HOUR_HEIGHT - 2);
              const widthPct = `${100 / slot.lanes}%` as const;
              const leftPct = `${(slot.lane * 100) / slot.lanes}%` as const;
              const tint = eventColor(slot.event, categories, colors.primary);
              return (
                <View key={slot.event.id} pointerEvents="box-none" style={[styles.eventLayer, { top, height }]}>
                  <Touch
                    testID={`cal-day-event-${slot.event.id}`}
                    onPress={() => openEvent(slot.event.id)}
                    style={[
                      styles.timedBlock,
                      { left: leftPct, width: widthPct, backgroundColor: tint, borderColor: colors.screen },
                    ]}
                  >
                    <Text variant="caption" color="onPrimary" numberOfLines={1}>
                      {slot.event.summary || say.untitled}
                    </Text>
                    <Text variant="caption" color="onPrimary" numberOfLines={1} style={styles.blockTime}>
                      {formatEventTime(slot.event, timeZone, false)}
                    </Text>
                  </Touch>
                </View>
              );
            })}

            {showNow && nowMinutes >= 0 && nowMinutes <= timeline.totalMinutes ? (
              <View testID="cal-now-line" pointerEvents="none" style={[styles.nowLineWrap, { top: nowTop }]}>
                <View style={[styles.nowDot, { backgroundColor: colors.danger }]} />
                <View style={[styles.nowLine, { backgroundColor: colors.danger }]} />
              </View>
            ) : null}
          </View>
        </ScrollView>
      </View>
    );
  }

  // Month view: swipeable month grid above the chosen day's agenda List.
  const weeks = monthGrid(date.getFullYear(), date.getMonth(), weekStart, today, hideWeekends);
  const selectedKey = dayKey(date);
  const headerCols = weekdayIndices(weekStart, hideWeekends);
  const monthHeader = (
    <View>
      {banners}
      <View testID="cal-month-grid" style={[styles.monthGrid, { borderBottomColor: colors.border }]} {...swipeResponder.panHandlers}>
        <View style={styles.weekRow}>
          {headerCols.map((d) => (
            <Text key={d} variant="caption" color="textSecondary" style={styles.weekdayLabel}>
              {say.weekdaysShort[d] ?? ""}
            </Text>
          ))}
        </View>
        {weeks.map((week, wi) => (
          <View key={wi} style={styles.weekRow}>
            {week.map((cell) => {
              const selected = cell.key === selectedKey;
              const hasEv = daysWithEvents.has(cell.key);
              return (
                <Touch
                  key={cell.key}
                  testID={`cal-day-${cell.key}`}
                  accessibilityState={{ selected }}
                  onPress={() => setDate(cell.date)}
                  style={styles.dayCell}
                >
                  <View
                    style={[
                      styles.dayCircle,
                      selected && { backgroundColor: colors.primary },
                      !selected && cell.isToday && { borderWidth: 1, borderColor: colors.primary },
                    ]}
                  >
                    <Text
                      variant="secondary"
                      color={selected ? "onPrimary" : cell.inMonth ? "text" : "textTertiary"}
                    >
                      {cell.date.getDate()}
                    </Text>
                  </View>
                  {hasEv && !selected ? <View style={[styles.dot, { backgroundColor: colors.primary }]} /> : <View style={styles.dotPlaceholder} />}
                </Touch>
              );
            })}
          </View>
        ))}
      </View>
      <Text variant="caption" color="textSecondary" accessibilityRole="header" style={styles.groupHeader}>
        {formatPeriodTitle(date, "day")}
      </Text>
    </View>
  );

  return (
    <View testID="cal-screen" style={styles.fill}>
      {toolbar}
      <List
        testID="cal-day-agenda"
        data={selectedAgendaItems}
        keyOf={(ev) => ev.id}
        estimatedItemSize={64}
        header={monthHeader}
        onRefresh={() => void handleRefresh()}
        refreshing={syncing}
        renderItem={(ev) => renderEventRow(ev, false)}
        empty={
          loadFailed ? undefined : (
            <EmptyState
              title={isSameDay(date, today) ? say.empty.noEventsToday : say.empty.noEventsOnDay}
              action={{ label: say.newEvent, onPress: openNewDefault }}
            />
          )
        }
      />
    </View>
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  padTop: { paddingTop: space.l },
  toolbarWrap: { borderBottomWidth: StyleSheet.hairlineWidth, paddingBottom: space.s },
  toolbarRow: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: space.m,
    maxWidth: CONTENT_WIDTH,
    width: "100%",
    alignSelf: "center",
  },
  navArrows: { flexDirection: "row", alignItems: "center" },
  viewBar: {
    flexDirection: "row",
    paddingHorizontal: space.l,
    gap: space.xs,
    maxWidth: CONTENT_WIDTH,
    width: "100%",
    alignSelf: "center",
  },
  viewTab: {
    flex: 1,
    minHeight: TOUCH,
    alignItems: "center",
    justifyContent: "center",
    borderRadius: radius.control,
  },
  tzBanner: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.xs,
    paddingHorizontal: space.l,
    paddingTop: space.xs,
    maxWidth: CONTENT_WIDTH,
    width: "100%",
    alignSelf: "center",
  },
  banners: { gap: space.s, paddingTop: space.s },
  monthGrid: { paddingHorizontal: space.s, paddingBottom: space.s, borderBottomWidth: StyleSheet.hairlineWidth },
  weekRow: { flexDirection: "row" },
  weekdayLabel: { flex: 1, textAlign: "center", paddingVertical: space.xs },
  dayCell: { flex: 1, minHeight: TOUCH, alignItems: "center", justifyContent: "center", gap: 2 },
  dayCircle: { width: 32, height: 32, borderRadius: 16, alignItems: "center", justifyContent: "center" },
  dot: { width: 4, height: 4, borderRadius: 2 },
  dotPlaceholder: { width: 4, height: 4 },
  swatch: { width: 4, height: 28, borderRadius: 2 },
  groupHeader: { paddingHorizontal: space.l, paddingTop: space.m, paddingBottom: space.xs, fontWeight: "600" },
  yearRow: { flexDirection: "row", gap: space.m, paddingHorizontal: space.l, paddingVertical: space.s },
  miniMonth: { flex: 1, gap: 2 },
  miniTitle: { textAlign: "center", paddingBottom: space.xs },
  miniCellText: { flex: 1, textAlign: "center" },
  miniCell: { flex: 1, height: 26, borderRadius: 13, alignItems: "center", justifyContent: "center" },
  tinyDot: { width: 3, height: 3, borderRadius: 1.5, position: "absolute", bottom: 2 },
  allDayStrip: {
    flexDirection: "row",
    flexWrap: "wrap",
    gap: space.xs,
    paddingHorizontal: space.l,
    paddingVertical: space.s,
    borderBottomWidth: StyleSheet.hairlineWidth,
  },
  allDayChip: { paddingHorizontal: space.s, paddingVertical: space.xs, borderRadius: radius.control },
  dayContent: { maxWidth: CONTENT_WIDTH, width: "100%", alignSelf: "center", paddingBottom: space.xl },
  timelineWrap: { position: "relative" },
  hourRow: { height: HOUR_HEIGHT, flexDirection: "row", borderBottomWidth: StyleSheet.hairlineWidth },
  hourLabel: { width: 52, textAlign: "right", paddingRight: space.s, paddingTop: space.xs },
  hourTrack: { flex: 1 },
  eventLayer: { position: "absolute", left: 56, right: space.m },
  timedBlock: {
    position: "absolute",
    top: 0,
    bottom: 0,
    paddingHorizontal: space.s,
    paddingVertical: space.xs,
    borderRadius: radius.control,
    borderWidth: 1,
    overflow: "hidden",
  },
  blockTime: { opacity: 0.85 },
  nowLineWrap: { position: "absolute", left: 48, right: 0, flexDirection: "row", alignItems: "center" },
  nowDot: { width: 8, height: 8, borderRadius: 4 },
  nowLine: { flex: 1, height: 2 },
});
