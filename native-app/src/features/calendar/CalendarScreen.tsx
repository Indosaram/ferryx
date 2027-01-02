import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Modal,
  ScrollView,
  StyleSheet,
  TextInput,
  useWindowDimensions,
  View,
} from "react-native";

import { Button, IconButton } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { Menu } from "../../ui/Menu";
import { MenuButton } from "../../ui/MenuButton";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT } from "../../ui/tokens";
import { Touch } from "../../ui/Touch";
import { CalendarSidebarContent, CalendarSidebarSheet } from "./CalendarSidebarSheet";
import {
  buildCategoryColorMap,
  buildGoogleCalendarUrl,
  buildMoveCalendarPayload,
  type CalendarExternalViews,
  combineIcsEvents,
  extractVEvents,
  filterEventsForView,
  filterWritableEvents,
  formatEventRange,
  formatToolbarLabel,
  getLocalTimezone,
  getTimezoneOptions,
  isReadOnlyEvent,
  isRecurringEvent,
  navigateDate,
  normalizeWeekStart,
  parseAllDayDate,
  parseAttendeeCounts,
  resolveEffectiveAccountId,
  resolveEffectiveView,
  resolveEventColors,
  toDisplayEvent,
  tr,
  truncateDescription,
} from "./calendarUtils";
import type {
  CalendarAccount,
  CalendarCategory,
  CalendarEvent,
  CalendarInfo,
  CalendarView,
  CreateCalendarEventInput,
  MobileCalendarView,
  NavigateAction,
  NormalizedCalendarEvent,
  QuickAddPreview,
  RecurringEditScope,
  TimezoneConverter,
  UpdateCalendarEventInput,
} from "./types";

export interface CalendarSyncBus {
  readonly subscribeEventsChanged: (listener: (accountId?: string) => void) => () => void;
  readonly subscribePreferencesChanged: (listener: () => void) => () => void;
}

export interface CalendarStorageAdapter {
  readonly getWeekStart: () => string | null;
}

export interface CalendarPlatformActions {
  readonly openExternal: (url: string) => Promise<void> | void;
  readonly exportIcsFile: (filename: string, content: string) => Promise<void> | void;
  readonly showToast: (kind: "success" | "warning" | "error", message: string) => void;
  readonly onPrint?: () => void;
}

export interface CalendarApiActions {
  readonly searchCalendarEvents: (accountId: string, query: string) => Promise<readonly CalendarEvent[]>;
  readonly createCalendarEvent: (input: CreateCalendarEventInput) => Promise<void>;
  readonly updateCalendarEvent: (input: UpdateCalendarEventInput) => Promise<void>;
  readonly exportCalendarIcs: (
    accountId: string,
    calendarIds: readonly string[] | undefined,
    start: string,
    end: string,
  ) => Promise<string>;
  readonly fetchEvents: () => Promise<void>;
  readonly reloadEvents: () => Promise<void>;
  readonly loadPreferences: () => Promise<void>;
  readonly refresh: () => Promise<void>;
  readonly toggleCalendar: (calendar: CalendarInfo) => Promise<void> | void;
  readonly duplicateEvent: (eventId: string) => Promise<void>;
  readonly exportSingleIcs: (event: CalendarEvent) => Promise<void>;
  readonly deleteEvent: (event: CalendarEvent, scope?: RecurringEditScope) => Promise<void>;
  readonly deleteSelectedEvents: (events: readonly CalendarEvent[]) => Promise<void>;
  readonly submitQuickAdd: (text: string) => Promise<void>;
}

export interface CalendarScreenProps {
  readonly accountId?: string;
  readonly accounts: readonly CalendarAccount[];
  readonly calendars: readonly CalendarInfo[];
  readonly activeCalendarIds: ReadonlySet<string>;
  readonly readOnlyCalendarIds: ReadonlySet<string>;
  readonly categories: readonly CalendarCategory[];
  readonly events: readonly CalendarEvent[];
  readonly loading: boolean;
  readonly loadingSlow?: boolean;
  readonly syncing: boolean;
  readonly error?: string | null;
  readonly isOffline: boolean;
  readonly reauthRequired: boolean;
  readonly onReauthorize?: () => void;
  readonly language: "en" | "ko";
  readonly selectedTimezone: string;
  readonly onChangeTimezone: (timezone: string) => void;
  readonly weekStart?: number | string;
  readonly hideWeekends?: boolean;
  readonly workingHoursStart?: string;
  readonly workingHoursEnd?: string;
  readonly quickAddText: string;
  readonly onChangeQuickAddText: (text: string) => void;
  readonly quickAddPreview?: QuickAddPreview | null;
  readonly paneWidth?: number | null;
  readonly initialDate?: Date;
  readonly now?: () => Date;
  readonly onCreateEvent: () => void;
  readonly onSelectEvent: (event: CalendarEvent) => void;
  readonly onEditEvent: (event: CalendarEvent) => void;
  readonly requestRecurringScope?: (
    event: CalendarEvent,
    mode: "edit" | "delete",
  ) => Promise<RecurringEditScope | null>;
  readonly api: CalendarApiActions;
  readonly platform: CalendarPlatformActions;
  readonly timezoneAdapter?: TimezoneConverter;
  readonly syncBus?: CalendarSyncBus;
  readonly storage?: CalendarStorageAdapter;
  readonly externalViews?: CalendarExternalViews;
}

const DESKTOP_VIEWS: readonly CalendarView[] = ["month", "week", "day", "agenda", "year"];
const MOBILE_VIEWS: readonly MobileCalendarView[] = ["day", "agenda"];
const SEARCH_DEBOUNCE_MS = 200;

export function CalendarScreen({
  accountId,
  accounts,
  calendars,
  activeCalendarIds,
  readOnlyCalendarIds,
  categories,
  events,
  loading,
  loadingSlow = false,
  syncing,
  error,
  isOffline,
  reauthRequired,
  onReauthorize,
  language,
  selectedTimezone,
  onChangeTimezone,
  weekStart,
  hideWeekends = false,
  workingHoursStart = "09:00",
  workingHoursEnd = "18:00",
  quickAddText,
  onChangeQuickAddText,
  quickAddPreview,
  paneWidth = null,
  initialDate,
  now = () => new Date(),
  onCreateEvent,
  onSelectEvent,
  onEditEvent,
  requestRecurringScope,
  api,
  platform,
  timezoneAdapter,
  syncBus,
  storage,
  externalViews,
}: CalendarScreenProps) {
  const { colors: themeColors } = useTheme();
  const { width: windowWidth, fontScale } = useWindowDimensions();
  const effectiveWidth = paneWidth !== null ? paneWidth : windowWidth;
  const isMobile = effectiveWidth < 640;
  const showInlineSidebar = effectiveWidth >= 1024;
  const isLargeText = fontScale >= LARGE_TEXT;

  const [view, setView] = useState<CalendarView>("month");
  const [date, setDate] = useState<Date>(() => initialDate ?? now());
  const effectiveView = resolveEffectiveView(view, isMobile);

  const effectiveAccountId = useMemo(
    () => resolveEffectiveAccountId(accountId, accounts),
    [accountId, accounts],
  );

  const weekStartsOn = useMemo(() => {
    const raw = weekStart ?? storage?.getWeekStart() ?? "0";
    return normalizeWeekStart(raw);
  }, [weekStart, storage]);

  const localTimezone = timezoneAdapter ? timezoneAdapter.localTimezone() : getLocalTimezone();
  const timezoneOptions = useMemo(() => getTimezoneOptions(localTimezone), [localTimezone]);

  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState<readonly CalendarEvent[]>([]);
  const [searchFocused, setSearchFocused] = useState(false);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const latestSearchRef = useRef("");

  const [selectedEventIds, setSelectedEventIds] = useState<readonly string[]>([]);
  const [sidebarSheetOpen, setSidebarSheetOpen] = useState(false);
  const [timezoneSheetOpen, setTimezoneSheetOpen] = useState(false);
  const [moveTargetEvents, setMoveTargetEvents] = useState<readonly CalendarEvent[] | null>(null);

  const [quickAddBusy, setQuickAddBusy] = useState(false);
  const [bulkBusy, setBulkBusy] = useState(false);
  const [mutatingEventId, setMutatingEventId] = useState<string | null>(null);
  const [togglingCalendarId, setTogglingCalendarId] = useState<string | null>(null);

  useEffect(() => {
    if (!syncBus) return undefined;
    const unsubEvents = syncBus.subscribeEventsChanged((detailAccountId) => {
      if (typeof detailAccountId === "string" && detailAccountId !== effectiveAccountId) {
        return;
      }
      void api.reloadEvents();
    });
    const unsubPrefs = syncBus.subscribePreferencesChanged(() => {
      void api.loadPreferences();
      void api.fetchEvents();
    });
    return () => {
      unsubEvents();
      unsubPrefs();
    };
  }, [syncBus, effectiveAccountId, api]);

  useEffect(() => {
    return () => {
      if (searchTimerRef.current !== null) {
        clearTimeout(searchTimerRef.current);
      }
    };
  }, []);

  const untitledLabel = tr(language, "Untitled event", "제목 없는 일정");
  const categoryColorMap = useMemo(() => buildCategoryColorMap(categories), [categories]);

  const toolbarLabel = useMemo(
    () => formatToolbarLabel(date, effectiveView, weekStartsOn, language),
    [date, effectiveView, weekStartsOn, language],
  );

  const displayEvents = useMemo(
    () =>
      events.map((ev) => toDisplayEvent(ev, selectedTimezone, untitledLabel, timezoneAdapter)),
    [events, selectedTimezone, untitledLabel, timezoneAdapter],
  );

  const visibleEvents = useMemo(
    () => filterEventsForView(displayEvents, date, effectiveView, weekStartsOn, hideWeekends),
    [displayEvents, date, effectiveView, weekStartsOn, hideWeekends],
  );

  const selectedEventIdSet = useMemo(() => new Set(selectedEventIds), [selectedEventIds]);

  const handleNavigate = useCallback(
    (action: NavigateAction) => {
      setDate((prev) => navigateDate(prev, action, effectiveView, now));
    },
    [effectiveView, now],
  );

  const resolveScope = useCallback(
    async (
      event: CalendarEvent,
      mode: "edit" | "delete",
    ): Promise<{ scope?: RecurringEditScope } | undefined> => {
      if (!isRecurringEvent(event) || !requestRecurringScope) {
        return { scope: undefined };
      }
      const scope = await requestRecurringScope(event, mode);
      return scope ? { scope } : undefined;
    },
    [requestRecurringScope],
  );

  const handleSearchChange = useCallback(
    (val: string) => {
      setSearchQuery(val);
      latestSearchRef.current = val;
      setSearchError(null);

      if (searchTimerRef.current !== null) {
        clearTimeout(searchTimerRef.current);
        searchTimerRef.current = null;
      }

      if (!val.trim()) {
        setSearchResults([]);
        setSearching(false);
        return;
      }

      if (isOffline) {
        setSearchResults([]);
        setSearching(false);
        setSearchError(
          tr(language, "You are offline. Search is unavailable.", "오프라인 상태여서 검색할 수 없습니다."),
        );
        return;
      }

      setSearching(true);
      searchTimerRef.current = setTimeout(() => {
        void (async () => {
          try {
            const results = await api.searchCalendarEvents(effectiveAccountId, val);
            if (latestSearchRef.current === val) {
              setSearchResults(results);
              setSearching(false);
            }
          } catch {
            if (latestSearchRef.current === val) {
              setSearchResults([]);
              setSearching(false);
              const msg = tr(
                language,
                "Couldn't search calendar events.",
                "캘린더 일정을 검색하지 못했습니다.",
              );
              setSearchError(msg);
              platform.showToast("error", msg);
            }
          }
        })();
      }, SEARCH_DEBOUNCE_MS);
    },
    [api, effectiveAccountId, isOffline, language, platform],
  );

  const openSearchResult = useCallback(
    (ev: CalendarEvent) => {
      setDate(ev.all_day ? parseAllDayDate(ev.dtstart) : new Date(ev.dtstart));
      onSelectEvent(ev);
      handleSearchChange("");
      setSearchFocused(false);
    },
    [onSelectEvent, handleSearchChange],
  );

  const handleQuickAddSubmit = useCallback(async () => {
    const trimmed = quickAddText.trim();
    if (!trimmed || quickAddBusy || isOffline) return;
    setQuickAddBusy(true);
    try {
      await api.submitQuickAdd(trimmed);
    } catch {
      platform.showToast(
        "error",
        tr(language, "Couldn't create the event.", "일정을 만들지 못했습니다."),
      );
    } finally {
      setQuickAddBusy(false);
    }
  }, [quickAddText, quickAddBusy, isOffline, api, platform, language]);

  const handleRefresh = useCallback(async () => {
    if (syncing || isOffline) return;
    try {
      await api.refresh();
    } catch {
      platform.showToast(
        "error",
        tr(language, "Couldn't refresh calendar.", "캘린더를 새로고침하지 못했습니다."),
      );
    }
  }, [syncing, isOffline, api, platform, language]);

  const handleToggleCalendar = useCallback(
    async (cal: CalendarInfo) => {
      if (togglingCalendarId !== null || isOffline) return;
      setTogglingCalendarId(cal.id);
      try {
        await api.toggleCalendar(cal);
      } catch {
        platform.showToast(
          "error",
          tr(language, "Couldn't update calendar visibility.", "캘린더 표시 상태를 변경하지 못했습니다."),
        );
      } finally {
        setTogglingCalendarId(null);
      }
    },
    [togglingCalendarId, isOffline, api, platform, language],
  );

  const toggleEventSelection = useCallback((eventId: string) => {
    setSelectedEventIds((prev) =>
      prev.includes(eventId) ? prev.filter((id) => id !== eventId) : [...prev, eventId],
    );
  }, []);

  const handleDuplicate = useCallback(
    async (event: CalendarEvent) => {
      if (mutatingEventId !== null || isOffline || isReadOnlyEvent(event, readOnlyCalendarIds)) {
        return;
      }
      setMutatingEventId(event.id);
      try {
        await api.duplicateEvent(event.id);
      } catch {
        platform.showToast(
          "error",
          tr(language, "Couldn't duplicate the event.", "일정을 복제하지 못했습니다."),
        );
      } finally {
        setMutatingEventId(null);
      }
    },
    [mutatingEventId, isOffline, readOnlyCalendarIds, api, platform, language],
  );

  const handleExportSingle = useCallback(
    async (event: CalendarEvent) => {
      if (isOffline) return;
      try {
        await api.exportSingleIcs(event);
      } catch {
        platform.showToast(
          "error",
          tr(language, "Couldn't export the event.", "일정을 내보내지 못했습니다."),
        );
      }
    },
    [isOffline, api, platform, language],
  );

  const handleDeleteSingle = useCallback(
    async (event: CalendarEvent) => {
      if (mutatingEventId !== null || isOffline || isReadOnlyEvent(event, readOnlyCalendarIds)) {
        return;
      }
      const resolved = await resolveScope(event, "delete");
      if (!resolved) return;
      setMutatingEventId(event.id);
      try {
        await api.deleteEvent(event, resolved.scope);
      } catch {
        platform.showToast(
          "error",
          tr(language, "Couldn't delete the event.", "일정을 삭제하지 못했습니다."),
        );
      } finally {
        setMutatingEventId(null);
      }
    },
    [mutatingEventId, isOffline, readOnlyCalendarIds, resolveScope, api, platform, language],
  );

  const handleOpenInGoogleCalendar = useCallback(
    (event: CalendarEvent) => {
      void platform.openExternal(buildGoogleCalendarUrl(event));
    },
    [platform],
  );

  const handleDeleteSelected = useCallback(async () => {
    if (bulkBusy || isOffline || selectedEventIds.length === 0) return;
    const selectedEvents = selectedEventIds
      .map((id) => events.find((e) => e.id === id))
      .filter((e): e is CalendarEvent => e !== undefined);
    const writable = filterWritableEvents(selectedEvents, readOnlyCalendarIds);
    if (writable.length === 0) {
      platform.showToast(
        "warning",
        tr(language, "Selected events are read-only.", "선택한 일정은 읽기 전용입니다."),
      );
      return;
    }
    setBulkBusy(true);
    try {
      await api.deleteSelectedEvents(writable);
      setSelectedEventIds([]);
    } catch {
      platform.showToast(
        "error",
        tr(language, "Couldn't delete the selected events.", "선택한 일정을 삭제하지 못했습니다."),
      );
    } finally {
      setBulkBusy(false);
    }
  }, [bulkBusy, isOffline, selectedEventIds, events, readOnlyCalendarIds, api, platform, language]);

  const handleExportSelected = useCallback(async () => {
    if (bulkBusy || isOffline || selectedEventIds.length === 0) return;
    setBulkBusy(true);
    try {
      const parts: string[] = [];
      for (const id of selectedEventIds) {
        const ev = events.find((e) => e.id === id);
        if (!ev) continue;
        const calendarIds = ev.google_calendar_id ? [ev.google_calendar_id] : undefined;
        const icsData = await api.exportCalendarIcs(
          ev.account_id,
          calendarIds,
          ev.dtstart,
          ev.dtend ?? ev.dtstart,
        );
        parts.push(...extractVEvents(icsData, ev.uid));
      }
      if (parts.length === 0) {
        platform.showToast(
          "warning",
          tr(language, "No exportable events found.", "내보낼 수 있는 일정이 없습니다."),
        );
        return;
      }
      const combined = combineIcsEvents(parts);
      await platform.exportIcsFile("exported_events.ics", combined);
      platform.showToast(
        "success",
        tr(language, "Exported selected events.", "선택한 일정을 내보냈습니다."),
      );
      setSelectedEventIds([]);
    } catch {
      platform.showToast(
        "error",
        tr(
          language,
          "Couldn't export the selected events.",
          "선택한 일정을 내보내지 못했습니다.",
        ),
      );
    } finally {
      setBulkBusy(false);
    }
  }, [bulkBusy, isOffline, selectedEventIds, events, api, platform, language]);

  const handleConfirmMoveCalendar = useCallback(
    async (targetCalendarId: string) => {
      if (!moveTargetEvents || bulkBusy || isOffline) return;
      const writable = filterWritableEvents(moveTargetEvents, readOnlyCalendarIds);
      if (writable.length === 0) {
        setMoveTargetEvents(null);
        platform.showToast(
          "warning",
          tr(language, "Read-only events cannot be moved.", "읽기 전용 일정은 이동할 수 없습니다."),
        );
        return;
      }
      setBulkBusy(true);
      try {
        let movedCount = 0;
        for (const ev of writable) {
          const resolved = await resolveScope(ev, "edit");
          if (!resolved) continue;
          await api.updateCalendarEvent(
            buildMoveCalendarPayload(ev, targetCalendarId, selectedTimezone, resolved.scope),
          );
          movedCount += 1;
        }
        if (movedCount > 0) {
          platform.showToast(
            "success",
            tr(language, "Moved to selected calendar.", "선택한 캘린더로 이동했습니다."),
          );
          await api.reloadEvents();
          setSelectedEventIds([]);
        }
        setMoveTargetEvents(null);
      } catch {
        platform.showToast(
          "error",
          tr(language, "Couldn't move the event.", "일정을 이동하지 못했습니다."),
        );
      } finally {
        setBulkBusy(false);
      }
    },
    [
      moveTargetEvents,
      bulkBusy,
      isOffline,
      readOnlyCalendarIds,
      resolveScope,
      api,
      selectedTimezone,
      platform,
      language,
    ],
  );

  const viewLabel = (v: CalendarView): string => {
    switch (v) {
      case "month":
        return tr(language, "Month", "월");
      case "week":
        return tr(language, "Week", "주");
      case "day":
        return tr(language, "Day", "일");
      case "agenda":
        return tr(language, "Agenda", "일정");
      case "year":
        return tr(language, "Year", "년");
    }
  };

  const renderEventRow = useCallback(
    (item: NormalizedCalendarEvent) => {
      const ev = item.resource;
      const readOnly = isReadOnlyEvent(ev, readOnlyCalendarIds);
      const selected = selectedEventIdSet.has(ev.id);
      const isBulk = selected && selectedEventIdSet.size > 1;
      const colors = resolveEventColors(ev, categoryColorMap, themeColors);
      const attendees = parseAttendeeCounts(ev);
      const rangeText = formatEventRange(ev, selectedTimezone, language);

      const badges: string[] = [];
      if (readOnly) badges.push(tr(language, "Read-only", "읽기 전용"));
      if (ev.event_type === "outOfOffice") badges.push(tr(language, "OOO", "부재중"));
      if (ev.event_type === "focusTime") badges.push(tr(language, "Focus", "집중"));
      if (isRecurringEvent(ev)) badges.push(tr(language, "Recurring", "반복"));
      if (ev.hangout_link) badges.push(tr(language, "Video", "화상"));
      if (attendees) badges.push(`${attendees.accepted}/${attendees.total}`);

      const descSnippet = truncateDescription(ev.description, 200);
      const detailParts = [
        rangeText,
        ev.location,
        badges.length > 0 ? badges.join(" · ") : undefined,
        descSnippet,
      ].filter((part): part is string => Boolean(part));

      const menuActions = isBulk
        ? [
            {
              label: tr(language, "Export selected ICS", "선택한 일정 ICS 내보내기"),
              disabled: bulkBusy || isOffline,
              onSelect: () => void handleExportSelected(),
            },
            ...(calendars.length > 1
              ? [
                  {
                    label: tr(language, "Move selected to calendar", "선택한 일정 캘린더 변경"),
                    disabled: bulkBusy || isOffline,
                    onSelect: () => {
                      const selectedList = selectedEventIds
                        .map((id) => events.find((e) => e.id === id))
                        .filter((e): e is CalendarEvent => e !== undefined);
                      setMoveTargetEvents(selectedList);
                    },
                  },
                ]
              : []),
            {
              label: tr(language, "Delete selected", "선택한 일정 삭제"),
              destructive: true,
              disabled: bulkBusy || isOffline,
              onSelect: () => void handleDeleteSelected(),
            },
          ]
        : [
            {
              label: tr(language, "View details", "상세 보기"),
              onSelect: () => onSelectEvent(ev),
            },
            {
              label: selected
                ? tr(language, "Deselect", "선택 해제")
                : tr(language, "Select", "선택"),
              onSelect: () => toggleEventSelection(ev.id),
            },
            {
              label: tr(language, "Edit", "수정"),
              disabled: readOnly || isOffline,
              onSelect: () => onEditEvent(ev),
            },
            {
              label: tr(language, "Duplicate", "복제"),
              disabled: readOnly || isOffline || mutatingEventId === ev.id,
              onSelect: () => void handleDuplicate(ev),
            },
            {
              label: tr(language, "Export ICS", "ICS 내보내기"),
              disabled: isOffline,
              onSelect: () => void handleExportSingle(ev),
            },
            ...(ev.uid
              ? [
                  {
                    label: tr(language, "Open in Google Calendar", "Google 캘린더에서 열기"),
                    onSelect: () => handleOpenInGoogleCalendar(ev),
                  },
                ]
              : []),
            ...(calendars.length > 1
              ? [
                  {
                    label: tr(language, "Change calendar", "캘린더 변경"),
                    disabled: readOnly || isOffline || bulkBusy,
                    onSelect: () => setMoveTargetEvents([ev]),
                  },
                ]
              : []),
            {
              label: tr(language, "Delete", "삭제"),
              destructive: true,
              disabled: readOnly || isOffline || mutatingEventId === ev.id,
              onSelect: () => void handleDeleteSingle(ev),
            },
          ];

      return (
        <View
          style={[
            styles.eventWrapper,
            {
              borderLeftColor: colors.borderColor,
              backgroundColor: colors.backgroundColor,
            },
            selected && { borderColor: themeColors.primary, borderWidth: 2 },
            readOnly && styles.readOnlyEvent,
          ]}
        >
          <Menu actions={menuActions} onLongPress>
            {(openMenu) => (
              <View style={styles.eventRow}>
                <Touch
                  testID={`calendar-event-${ev.id}`}
                  accessibilityRole="button"
                  accessibilityLabel={`${item.title}, ${detailParts.join(", ")}`}
                  accessibilityState={{ selected }}
                  onPress={() => onSelectEvent(ev)}
                  onLongPress={openMenu ?? (() => toggleEventSelection(ev.id))}
                  style={styles.eventTouch}
                >
                  <View style={styles.eventContent}>
                    <Text
                      variant="headline"
                      style={[styles.eventTitle, { color: colors.textColor }]}
                    >
                      {item.title}
                    </Text>
                    <Text variant="caption" style={{ color: colors.textColor }}>
                      {rangeText}
                      {ev.location ? ` · ${ev.location}` : ""}
                    </Text>
                    {badges.length > 0 ? (
                      <Text variant="caption" style={[styles.eventBadges, { color: colors.textColor }]}>
                        {badges.join(" · ")}
                      </Text>
                    ) : null}
                  </View>
                </Touch>
                <MenuButton
                  testID={`calendar-event-menu-${ev.id}`}
                  label={tr(language, `Actions for ${item.title}`, `${item.title} 작업`)}
                  actions={menuActions}
                />
              </View>
            )}
          </Menu>
        </View>
      );
    },
    [
      readOnlyCalendarIds,
      selectedEventIdSet,
      categoryColorMap,
      themeColors,
      selectedTimezone,
      language,
      bulkBusy,
      isOffline,
      calendars.length,
      selectedEventIds,
      events,
      onSelectEvent,
      toggleEventSelection,
      onEditEvent,
      mutatingEventId,
      handleDuplicate,
      handleExportSingle,
      handleOpenInGoogleCalendar,
      handleDeleteSingle,
      handleExportSelected,
      handleDeleteSelected,
    ],
  );

  const switcherViews: readonly CalendarView[] = isMobile ? MOBILE_VIEWS : DESKTOP_VIEWS;

  const listHeader = (
    <View style={styles.headerBlock}>
      {isOffline ? (
        <View
          testID="calendar-offline-banner"
          style={[
            styles.offlineBanner,
            { backgroundColor: themeColors.surface, borderColor: themeColors.border },
          ]}
        >
          <Status kind="offline" label={tr(language, "Offline", "오프라인")} />
          <Text variant="caption" color="textSecondary">
            {tr(
              language,
              "Showing saved events. Changes require a connection.",
              "저장된 일정을 표시 중입니다. 변경하려면 인터넷 연결이 필요합니다.",
            )}
          </Text>
        </View>
      ) : null}

      {reauthRequired ? (
        <View testID="calendar-reauth-banner">
          <ErrorNote
            message={tr(
              language,
              "Your calendar account needs to be reauthorized to sync events.",
              "일정을 동기화하려면 캘린더 계정을 다시 인증해야 합니다.",
            )}
            action={
              onReauthorize
                ? {
                    label: tr(language, "Reauthorize", "다시 인증"),
                    onPress: onReauthorize,
                  }
                : undefined
            }
          />
        </View>
      ) : null}

      {error ? (
        <View testID="calendar-error-banner">
          <ErrorNote
            message={error}
            action={{
              label: tr(language, "Try again", "다시 시도"),
              onPress: () => void handleRefresh(),
            }}
          />
        </View>
      ) : null}

      <View style={[styles.toolbarRow, isLargeText && styles.stackedRow]}>
        <View style={[styles.navGroup, isLargeText && styles.wrapRow]}>
          <Button
            testID="calendar-nav-today"
            kind="secondary"
            label={tr(language, "Today", "오늘")}
            onPress={() => handleNavigate("TODAY")}
          />
          <Button
            testID="calendar-nav-prev"
            kind="secondary"
            label={tr(language, "Prev", "이전")}
            onPress={() => handleNavigate("PREV")}
          />
          <Button
            testID="calendar-nav-next"
            kind="secondary"
            label={tr(language, "Next", "다음")}
            onPress={() => handleNavigate("NEXT")}
          />
        </View>

        <Text
          testID="calendar-toolbar-label"
          variant="title"
          accessibilityRole="header"
          style={styles.toolbarLabel}
        >
          {toolbarLabel}
        </Text>

        <View style={[styles.actionGroup, isLargeText && styles.wrapRow]}>
          {!showInlineSidebar ? (
            <Button
              testID="calendar-open-filters"
              kind="secondary"
              label={tr(language, "Calendars", "캘린더")}
              onPress={() => setSidebarSheetOpen(true)}
            />
          ) : null}
          <Button
            testID="calendar-timezone-button"
            kind="secondary"
            label={selectedTimezone}
            onPress={() => setTimezoneSheetOpen(true)}
          />
          {platform.onPrint ? (
            <Button
              testID="calendar-print-button"
              kind="secondary"
              label={tr(language, "Print", "인쇄")}
              onPress={platform.onPrint}
            />
          ) : null}
          <IconButton
            testID="calendar-refresh-button"
            icon="refresh"
            label={tr(language, "Refresh calendar", "캘린더 새로고침")}
            disabled={syncing || isOffline}
            onPress={() => void handleRefresh()}
          />
          <Button
            testID="calendar-create-button"
            kind="primary"
            label={tr(language, "New event", "새 일정")}
            disabled={isOffline}
            onPress={onCreateEvent}
          />
        </View>
      </View>

      <View
        testID="calendar-view-switcher"
        accessibilityRole="tablist"
        style={styles.switcherRow}
      >
        {switcherViews.map((v) => {
          const active = isMobile
            ? view === v || (v === "day" && view !== "agenda")
            : view === v;
          return (
            <Touch
              key={v}
              testID={`calendar-view-${v}`}
              accessibilityRole="tab"
              accessibilityLabel={viewLabel(v)}
              accessibilityState={{ selected: active }}
              onPress={() => setView(v)}
              style={[
                styles.switcherTab,
                {
                  backgroundColor: active ? themeColors.primary : themeColors.control,
                },
              ]}
            >
              <Text
                variant="secondary"
                color={active ? "onPrimary" : "text"}
                style={styles.switcherText}
              >
                {viewLabel(v)}
              </Text>
            </Touch>
          );
        })}
      </View>

      <View style={styles.inputSection}>
        <TextInput
          testID="calendar-search-input"
          value={searchQuery}
          onChangeText={handleSearchChange}
          onFocus={() => setSearchFocused(true)}
          onSubmitEditing={() => {
            if (searchResults.length === 1 && searchResults[0]) {
              openSearchResult(searchResults[0]);
            }
          }}
          placeholder={tr(language, "Search events", "일정 검색")}
          placeholderTextColor={themeColors.textTertiary}
          accessibilityLabel={tr(language, "Search calendar events", "캘린더 일정 검색")}
          returnKeyType="search"
          clearButtonMode="while-editing"
          style={[
            styles.textInput,
            {
              backgroundColor: themeColors.surface,
              borderColor: themeColors.inputBorder,
              color: themeColors.text,
            },
          ]}
        />

        {searchFocused && searchQuery.trim().length > 0 ? (
          <View
            testID="calendar-search-results"
            style={[
              styles.searchDropdown,
              { backgroundColor: themeColors.raised, borderColor: themeColors.border },
            ]}
          >
            <ScrollView keyboardShouldPersistTaps="handled">
              {searching ? (
                <Loading
                  inline
                  label={tr(language, "Searching events", "일정 검색 중")}
                />
              ) : searchError ? (
                <ErrorNote message={searchError} />
              ) : searchResults.length === 0 ? (
                <Text variant="secondary" color="textSecondary" style={styles.noResults}>
                  {tr(language, "No matching events", "일치하는 일정이 없습니다")}
                </Text>
              ) : (
                searchResults.map((ev) => (
                  <Row
                    key={ev.id}
                    testID={`calendar-search-result-${ev.id}`}
                    title={ev.summary || untitledLabel}
                    detail={[
                      formatEventRange(ev, selectedTimezone, language),
                      ev.location,
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                    onPress={() => openSearchResult(ev)}
                  />
                ))
              )}
            </ScrollView>
          </View>
        ) : null}
      </View>

      <View style={styles.inputSection}>
        <View style={[styles.quickAddRow, isLargeText && styles.stackedRow]}>
          <TextInput
            testID="calendar-quick-add-input"
            value={quickAddText}
            onChangeText={onChangeQuickAddText}
            onSubmitEditing={() => void handleQuickAddSubmit()}
            editable={!quickAddBusy && !isOffline}
            placeholder={tr(
              language,
              "Quick add (e.g. Lunch tomorrow 12pm)",
              "빠른 추가 (예: 내일 오후 12시 점심)",
            )}
            placeholderTextColor={themeColors.textTertiary}
            accessibilityLabel={tr(language, "Quick add event", "일정 빠른 추가")}
            returnKeyType="done"
            style={[
              styles.textInput,
              styles.quickAddInput,
              {
                backgroundColor: themeColors.surface,
                borderColor: themeColors.inputBorder,
                color: themeColors.text,
              },
            ]}
          />
          <Button
            testID="calendar-quick-add-submit"
            kind="primary"
            label={tr(language, "Add", "추가")}
            busy={quickAddBusy}
            disabled={!quickAddText.trim() || isOffline}
            onPress={() => void handleQuickAddSubmit()}
          />
        </View>
        {quickAddPreview ? (
          <View
            testID="calendar-quick-add-preview"
            style={[
              styles.previewBox,
              { backgroundColor: themeColors.surface, borderColor: themeColors.border },
            ]}
          >
            <Text variant="caption" color="text">
              {quickAddPreview.summary} · {quickAddPreview.start} · {quickAddPreview.end}
              {quickAddPreview.location ? ` · ${quickAddPreview.location}` : ""}
            </Text>
            {quickAddPreview.isAssumed ? (
              <Text variant="caption" color="warning" style={styles.assumedWarning}>
                {tr(language, "Assumed time", "추정 시간")}
              </Text>
            ) : null}
          </View>
        ) : null}
      </View>

      {selectedEventIds.length > 0 ? (
        <View
          testID="calendar-bulk-toolbar"
          style={[
            styles.bulkToolbar,
            { backgroundColor: themeColors.surface, borderColor: themeColors.border },
          ]}
        >
          <Text variant="secondary" color="text" style={styles.bulkCount}>
            {tr(
              language,
              `${selectedEventIds.length} selected`,
              `${selectedEventIds.length}개 선택됨`,
            )}
          </Text>
          <View style={styles.wrapRow}>
            <Button
              testID="calendar-bulk-delete"
              kind="destructive"
              label={tr(language, "Delete", "삭제")}
              busy={bulkBusy}
              disabled={isOffline}
              onPress={() => void handleDeleteSelected()}
            />
            {calendars.length > 1 ? (
              <Button
                testID="calendar-bulk-move"
                kind="secondary"
                label={tr(language, "Move", "이동")}
                disabled={bulkBusy || isOffline}
                onPress={() => {
                  const selectedList = selectedEventIds
                    .map((id) => events.find((e) => e.id === id))
                    .filter((e): e is CalendarEvent => e !== undefined);
                  setMoveTargetEvents(selectedList);
                }}
              />
            ) : null}
            <Button
              testID="calendar-bulk-export"
              kind="secondary"
              label={tr(language, "Export ICS", "ICS 내보내기")}
              busy={bulkBusy}
              disabled={isOffline}
              onPress={() => void handleExportSelected()}
            />
            <Button
              testID="calendar-bulk-deselect"
              kind="plain"
              label={tr(language, "Clear", "해제")}
              onPress={() => setSelectedEventIds([])}
            />
          </View>
        </View>
      ) : null}

      {loading && events.length > 0 ? (
        <Loading
          inline
          label={tr(language, "Loading calendar events", "캘린더 일정 불러오는 중")}
        />
      ) : null}
    </View>
  );

  const renderMainBody = () => {
    if (loading && events.length === 0) {
      return (
        <View style={styles.flex}>
          {listHeader}
          <Loading
            label={tr(language, "Loading calendar events", "캘린더 일정 불러오는 중")}
            slow={
              loadingSlow
                ? {
                    message: tr(
                      language,
                      "This is taking longer than usual.",
                      "평소보다 시간이 오래 걸리고 있습니다.",
                    ),
                    onRetry: () => void handleRefresh(),
                  }
                : undefined
            }
          />
        </View>
      );
    }

    if (view === "year" && !isMobile && externalViews?.renderYearView) {
      return (
        <View style={styles.flex} testID="calendar-year-view-container">
          {listHeader}
          {externalViews.renderYearView({
            date,
            events,
            onSelectDate: (d) => {
              setDate(d);
              setView("day");
            },
            onSelectEvent,
          })}
        </View>
      );
    }

    if (isMobile && view !== "agenda" && externalViews?.renderMobileDayView) {
      return (
        <View style={styles.flex} testID="calendar-mobile-day-view-container">
          {listHeader}
          {externalViews.renderMobileDayView({
            date,
            events: visibleEvents,
            workingHoursStart,
            workingHoursEnd,
            onSelectEvent,
          })}
        </View>
      );
    }

    return (
      <List
        testID="calendar-event-list"
        data={visibleEvents}
        keyOf={(item) => item.id}
        renderItem={renderEventRow}
        estimatedItemSize={84}
        header={listHeader}
        empty={
          !error ? (
            <EmptyState
              title={tr(language, "No events", "일정이 없습니다")}
              message={tr(
                language,
                "There are no events scheduled for this period.",
                "이 기간에 예정된 일정이 없습니다.",
              )}
              action={
                !isOffline
                  ? {
                      label: tr(language, "New event", "새 일정"),
                      onPress: onCreateEvent,
                    }
                  : undefined
              }
            />
          ) : undefined
        }
        onRefresh={isOffline ? undefined : () => void handleRefresh()}
        refreshing={syncing}
      />
    );
  };

  return (
    <View
      testID="calendar-screen"
      style={[styles.root, { backgroundColor: themeColors.screen }]}
    >
      <View style={styles.layoutRow}>
        {showInlineSidebar ? (
          <View
            testID="calendar-inline-sidebar"
            style={[styles.inlineSidebar, { borderRightColor: themeColors.border }]}
          >
            <CalendarSidebarContent
              date={date}
              onSelectDate={setDate}
              accounts={accounts}
              calendars={calendars}
              activeCalendarIds={activeCalendarIds}
              readOnlyCalendarIds={readOnlyCalendarIds}
              effectiveAccountId={effectiveAccountId}
              reauthRequired={reauthRequired}
              events={events}
              weekStartsOn={weekStartsOn}
              isOffline={isOffline}
              togglingCalendarId={togglingCalendarId}
              onToggleCalendar={(cal) => void handleToggleCalendar(cal)}
              language={language}
              externalViews={externalViews}
            />
          </View>
        ) : null}

        <View style={styles.flex}>{renderMainBody()}</View>
      </View>

      <Modal
        visible={sidebarSheetOpen && !showInlineSidebar}
        animationType="slide"
        presentationStyle="pageSheet"
        onRequestClose={() => setSidebarSheetOpen(false)}
      >
        <CalendarSidebarSheet
          visible={sidebarSheetOpen && !showInlineSidebar}
          onClose={() => setSidebarSheetOpen(false)}
          date={date}
          onSelectDate={(d) => {
            setDate(d);
            setSidebarSheetOpen(false);
          }}
          accounts={accounts}
          calendars={calendars}
          activeCalendarIds={activeCalendarIds}
          readOnlyCalendarIds={readOnlyCalendarIds}
          effectiveAccountId={effectiveAccountId}
          reauthRequired={reauthRequired}
          events={events}
          weekStartsOn={weekStartsOn}
          isOffline={isOffline}
          togglingCalendarId={togglingCalendarId}
          onToggleCalendar={(cal) => void handleToggleCalendar(cal)}
          language={language}
          externalViews={externalViews}
        />
      </Modal>

      <Modal
        visible={timezoneSheetOpen}
        animationType="slide"
        presentationStyle="pageSheet"
        onRequestClose={() => setTimezoneSheetOpen(false)}
      >
        <Sheet
          title={tr(language, "Time zone", "시간대")}
          onClose={() => setTimezoneSheetOpen(false)}
        >
          <RowGroup>
            {timezoneOptions.map((tz) => (
              <Row
                key={tz}
                testID={`calendar-tz-${tz}`}
                title={tz}
                selected={tz === selectedTimezone}
                onPress={() => {
                  onChangeTimezone(tz);
                  setTimezoneSheetOpen(false);
                }}
              />
            ))}
          </RowGroup>
        </Sheet>
      </Modal>

      <Modal
        visible={moveTargetEvents !== null}
        animationType="slide"
        presentationStyle="pageSheet"
        onRequestClose={() => setMoveTargetEvents(null)}
      >
        <Sheet
          title={tr(language, "Move to calendar", "캘린더로 이동")}
          onClose={() => setMoveTargetEvents(null)}
        >
          <RowGroup>
            {calendars
              .filter((c) => !c.read_only && !readOnlyCalendarIds.has(c.id))
              .map((cal) => (
                <Row
                  key={cal.id}
                  testID={`calendar-move-target-${cal.id}`}
                  title={cal.summary}
                  disabled={bulkBusy || isOffline}
                  onPress={() => void handleConfirmMoveCalendar(cal.id)}
                />
              ))}
          </RowGroup>
        </Sheet>
      </Modal>
    </View>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  flex: { flex: 1 },
  layoutRow: { flex: 1, flexDirection: "row" },
  inlineSidebar: {
    width: 280,
    borderRightWidth: StyleSheet.hairlineWidth,
    paddingTop: 12,
  },
  headerBlock: { gap: 12, paddingHorizontal: 16, paddingTop: 12, paddingBottom: 8 },
  offlineBanner: {
    padding: 12,
    borderRadius: 10,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 6,
  },
  toolbarRow: {
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 8,
  },
  stackedRow: { flexDirection: "column", alignItems: "stretch" },
  navGroup: { flexDirection: "row", alignItems: "center", gap: 6 },
  actionGroup: { flexDirection: "row", alignItems: "center", gap: 6, flexWrap: "wrap" },
  wrapRow: { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: 6 },
  toolbarLabel: { fontWeight: "700" },
  switcherRow: { flexDirection: "row", flexWrap: "wrap", gap: 6 },
  switcherTab: {
    minHeight: 40,
    paddingHorizontal: 14,
    paddingVertical: 8,
    borderRadius: 20,
    justifyContent: "center",
    alignItems: "center",
  },
  switcherText: { fontWeight: "600" },
  inputSection: { gap: 6 },
  textInput: {
    minHeight: 44,
    paddingHorizontal: 12,
    paddingVertical: 8,
    borderRadius: 10,
    borderWidth: 1,
    fontSize: 15,
  },
  searchDropdown: {
    borderRadius: 10,
    borderWidth: StyleSheet.hairlineWidth,
    paddingVertical: 6,
  },
  noResults: { padding: 12, textAlign: "center" },
  quickAddRow: { flexDirection: "row", alignItems: "center", gap: 8 },
  quickAddInput: { flex: 1 },
  previewBox: {
    padding: 10,
    borderRadius: 8,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 4,
  },
  assumedWarning: { fontWeight: "600" },
  bulkToolbar: {
    padding: 12,
    borderRadius: 10,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 8,
  },
  bulkCount: { fontWeight: "600" },
  eventWrapper: {
    marginHorizontal: 16,
    marginVertical: 4,
    borderRadius: 10,
    borderLeftWidth: 4,
    overflow: "hidden",
  },
  readOnlyEvent: { opacity: 0.8 },
  eventRow: {
    flexDirection: "row",
    alignItems: "center",
    paddingRight: 8,
    gap: 8,
  },
  eventTouch: {
    flex: 1,
    paddingHorizontal: 12,
    paddingVertical: 10,
  },
  eventContent: { flex: 1, gap: 3 },
  eventTitle: { fontSize: 15 },
  eventBadges: { fontWeight: "500" },
});
