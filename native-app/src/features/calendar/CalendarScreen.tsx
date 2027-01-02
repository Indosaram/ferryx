import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Modal,
  StyleSheet,
  Text,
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
import { Touch } from "../../ui/Touch";
import { CalendarSidebarContent, CalendarSidebarSheet } from "./CalendarSidebarSheet";
import {
  buildCategoryColorMap,
  buildGoogleCalendarUrl,
  buildMoveCalendarPayload,
  combineIcsEvents,
  DEFAULT_PALETTE,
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
  CalendarDisplayEvent,
  CalendarEvent,
  CalendarScreenProps,
  CalendarViewMode,
  NavigationAction,
  RecurringScope,
} from "./types";

const DESKTOP_VIEWS: readonly CalendarViewMode[] = ["month", "week", "day", "agenda", "year"];
const MOBILE_VIEWS: readonly ("day" | "agenda")[] = ["day", "agenda"];
const LARGE_TEXT_SCALE = 1.35;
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
  palette: paletteOverrides,
}: CalendarScreenProps) {
  const { width: windowWidth, fontScale } = useWindowDimensions();
  const effectiveWidth = paneWidth !== null ? paneWidth : windowWidth;
  const isMobile = effectiveWidth < 640;
  const showInlineSidebar = effectiveWidth >= 1024;
  const isLargeText = fontScale >= LARGE_TEXT_SCALE;

  const palette = useMemo(
    () => ({ ...DEFAULT_PALETTE, ...paletteOverrides }),
    [paletteOverrides],
  );

  // Contract Section 2: starts in "month" view at current Date.
  // CHECK: Defect #1 fixed via `effectiveView` so mobile navigates by day when not in agenda.
  const [view, setView] = useState<CalendarViewMode>("month");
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

  const localTimezone = timezoneAdapter?.localTimezone ?? getLocalTimezone();
  const timezoneOptions = useMemo(() => getTimezoneOptions(localTimezone), [localTimezone]);

  // Search combobox state (Contract Section 7)
  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState<readonly CalendarEvent[]>([]);
  const [searchFocused, setSearchFocused] = useState(false);
  const [searching, setSearching] = useState(false);
  const [searchError, setSearchError] = useState<string | null>(null);
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const latestSearchRef = useRef("");

  // Selection & modals/sheets
  const [selectedEventIds, setSelectedEventIds] = useState<readonly string[]>([]);
  const [sidebarSheetOpen, setSidebarSheetOpen] = useState(false);
  const [timezoneSheetOpen, setTimezoneSheetOpen] = useState(false);
  const [moveTargetEvents, setMoveTargetEvents] = useState<readonly CalendarEvent[] | null>(null);

  // Double-tap / in-flight guards (fixes Defect #17)
  const [quickAddBusy, setQuickAddBusy] = useState(false);
  const [bulkBusy, setBulkBusy] = useState(false);
  const [mutatingEventId, setMutatingEventId] = useState<string | null>(null);
  const [togglingCalendarId, setTogglingCalendarId] = useState<string | null>(null);

  // Cross-surface sync (Contract Section 10; CHECK: replaces web `window.addEventListener`)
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

  // Fixes Defect #3: `weekStartsOn` is included in `useMemo` dependencies.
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
    (action: NavigationAction) => {
      setDate((prev) => navigateDate(prev, action, effectiveView, now));
    },
    [effectiveView, now],
  );

  const resolveScope = useCallback(
    async (
      event: CalendarEvent,
      mode: "edit" | "delete",
    ): Promise<{ scope?: RecurringScope } | undefined> => {
      if (!isRecurringEvent(event) || !requestRecurringScope) {
        return { scope: undefined };
      }
      const scope = await requestRecurringScope(event, mode);
      return scope ? { scope } : undefined;
    },
    [requestRecurringScope],
  );

  // Search with 200ms debounce and stale-response race protection (Contract Section 7)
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

  // Quick Add with double-tap guard (Contract Section 8 & Defect #17)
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
    async (cal: CalendarScreenProps["calendars"][number]) => {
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
    // Fixes Defect #6: skip read-only events during bulk delete.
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

  // Fixes Defect #8: uses actual event dtend || dtstart and extracts individual VEVENT blocks.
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

  // Fixes Defects #6 & #7: blocks read-only events and sends full event fields on move.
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
        await Promise.all(
          writable.map(async (ev) => {
            const resolved = await resolveScope(ev, "edit");
            if (!resolved) return;
            await api.updateCalendarEvent(
              buildMoveCalendarPayload(ev, targetCalendarId, selectedTimezone, resolved.scope),
            );
          }),
        );
        platform.showToast(
          "success",
          tr(language, "Moved to selected calendar.", "선택한 캘린더로 이동했습니다."),
        );
        await api.reloadEvents();
        setSelectedEventIds([]);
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

  const viewLabel = (v: CalendarViewMode): string => {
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
    (item: CalendarDisplayEvent) => {
      const ev = item.resource;
      const readOnly = isReadOnlyEvent(ev, readOnlyCalendarIds);
      const selected = selectedEventIdSet.has(ev.id);
      const isBulk = selected && selectedEventIdSet.size > 1;
      const colors = resolveEventColors(ev, categoryColorMap, palette);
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
              onSelect: () => void api.exportSingleIcs(ev),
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
                    // Fixes Defect #6: disabled when event is read-only.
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
            selected && { borderColor: palette.primary, borderWidth: 2 },
            readOnly && styles.readOnlyEvent,
          ]}
        >
          <Menu actions={menuActions} onLongPress>
            {(openMenu) => (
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
                    style={[styles.eventTitle, { color: colors.textColor }]}
                  >
                    {item.title}
                  </Text>
                  <Text style={[styles.eventMeta, { color: colors.textColor }]}>
                    {rangeText}
                    {ev.location ? ` · ${ev.location}` : ""}
                  </Text>
                  {badges.length > 0 ? (
                    <Text style={[styles.eventBadges, { color: colors.textColor }]}>
                      {badges.join(" · ")}
                    </Text>
                  ) : null}
                </View>
                <MenuButton
                  testID={`calendar-event-menu-${ev.id}`}
                  label={tr(language, `Actions for ${item.title}`, `${item.title} 작업`)}
                  actions={menuActions}
                />
              </Touch>
            )}
          </Menu>
        </View>
      );
    },
    [
      readOnlyCalendarIds,
      selectedEventIdSet,
      categoryColorMap,
      palette,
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
      api,
      handleOpenInGoogleCalendar,
      handleDeleteSingle,
      handleExportSelected,
      handleDeleteSelected,
    ],
  );

  const switcherViews: readonly CalendarViewMode[] = isMobile ? MOBILE_VIEWS : DESKTOP_VIEWS;

  const listHeader = (
    <View style={styles.headerBlock}>
      {/* Offline status banner (Contract Section 15) */}
      {isOffline ? (
        <View
          testID="calendar-offline-banner"
          style={[styles.offlineBanner, { backgroundColor: palette.surface, borderColor: palette.border }]}
        >
          <Status kind="offline" label={tr(language, "Offline", "오프라인")} />
          <Text style={[styles.offlineText, { color: palette.textSecondary }]}>
            {tr(
              language,
              "Showing saved events. Changes require a connection.",
              "저장된 일정을 표시 중입니다. 변경하려면 인터넷 연결이 필요합니다.",
            )}
          </Text>
        </View>
      ) : null}

      {/* Reauthorization banner (Contract Section 2) */}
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

      {/* Error banner */}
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

      {/* Top toolbar: Period navigation + Primary actions */}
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
          accessibilityRole="header"
          style={[styles.toolbarLabel, { color: palette.text }]}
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

      {/* View switcher (Contract Section 2) */}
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
                  backgroundColor: active ? palette.primary : palette.control,
                },
              ]}
            >
              <Text
                style={[
                  styles.switcherText,
                  { color: active ? palette.onPrimary : palette.text },
                ]}
              >
                {viewLabel(v)}
              </Text>
            </Touch>
          );
        })}
      </View>

      {/* Search combobox (Contract Section 7; CHECK: IME-safe on native TextInput) */}
      <View style={styles.inputSection}>
        <TextInput
          testID="calendar-search-input"
          value={searchQuery}
          onChangeText={handleSearchChange}
          onFocus={() => setSearchFocused(true)}
          onBlur={() => setSearchFocused(false)}
          onSubmitEditing={() => {
            // CHECK: Fixes Defect #9 — native `onSubmitEditing` fires on committed submit,
            // avoiding Hangul IME intermediate keydown commits.
            if (searchResults.length === 1 && searchResults[0]) {
              openSearchResult(searchResults[0]);
            }
          }}
          placeholder={tr(language, "Search events", "일정 검색")}
          placeholderTextColor={palette.textTertiary}
          accessibilityLabel={tr(language, "Search calendar events", "캘린더 일정 검색")}
          returnKeyType="search"
          clearButtonMode="while-editing"
          style={[
            styles.textInput,
            {
              backgroundColor: palette.surface,
              borderColor: palette.inputBorder,
              color: palette.text,
            },
          ]}
        />

        {searchFocused && searchQuery.trim().length > 0 ? (
          <View
            testID="calendar-search-results"
            style={[
              styles.searchDropdown,
              { backgroundColor: palette.raised, borderColor: palette.border },
            ]}
          >
            {searching ? (
              <Loading
                inline
                label={tr(language, "Searching events", "일정 검색 중")}
              />
            ) : searchError ? (
              <ErrorNote message={searchError} />
            ) : searchResults.length === 0 ? (
              <Text style={[styles.noResults, { color: palette.textSecondary }]}>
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
          </View>
        ) : null}
      </View>

      {/* Quick Add (Contract Section 8) */}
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
            placeholderTextColor={palette.textTertiary}
            accessibilityLabel={tr(language, "Quick add event", "일정 빠른 추가")}
            returnKeyType="done"
            style={[
              styles.textInput,
              styles.quickAddInput,
              {
                backgroundColor: palette.surface,
                borderColor: palette.inputBorder,
                color: palette.text,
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
              { backgroundColor: palette.surface, borderColor: palette.border },
            ]}
          >
            <Text style={[styles.previewText, { color: palette.text }]}>
              {quickAddPreview.summary} · {quickAddPreview.start} · {quickAddPreview.end}
              {quickAddPreview.location ? ` · ${quickAddPreview.location}` : ""}
            </Text>
            {quickAddPreview.isAssumed ? (
              <Text style={[styles.assumedWarning, { color: palette.onWarningContainer }]}>
                {tr(language, "Assumed time", "추정 시간")}
              </Text>
            ) : null}
          </View>
        ) : null}
      </View>

      {/* Bulk action toolbar (Contract Section 5) */}
      {selectedEventIds.length > 0 ? (
        <View
          testID="calendar-bulk-toolbar"
          style={[
            styles.bulkToolbar,
            { backgroundColor: palette.surface, borderColor: palette.border },
          ]}
        >
          <Text style={[styles.bulkCount, { color: palette.text }]}>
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

      {/* Non-blocking inline loading indicator when refreshing with existing events */}
      {loading && events.length > 0 ? (
        <Loading
          inline
          label={tr(language, "Loading calendar events", "캘린더 일정 불러오는 중")}
        />
      ) : null}
    </View>
  );

  // Content routing (Contract Section 2)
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
                      " 평소보다 시간이 오래 걸리고 있습니다.",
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
      style={[styles.root, { backgroundColor: palette.background }]}
    >
      <View style={styles.layoutRow}>
        {showInlineSidebar ? (
          <View
            testID="calendar-inline-sidebar"
            style={[styles.inlineSidebar, { borderRightColor: palette.border }]}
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
              palette={palette}
            />
          </View>
        ) : null}

        <View style={styles.flex}>{renderMainBody()}</View>
      </View>

      {/* Mobile / tablet sidebar modal sheet */}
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
          palette={palette}
        />
      </Modal>

      {/* Timezone picker sheet (fixes Defect #11 with deduplicated options) */}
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

      {/* Move to calendar sheet */}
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
  offlineText: { fontSize: 13 },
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
  toolbarLabel: { fontSize: 18, fontWeight: "700" },
  switcherRow: { flexDirection: "row", flexWrap: "wrap", gap: 6 },
  switcherTab: {
    minHeight: 40,
    paddingHorizontal: 14,
    paddingVertical: 8,
    borderRadius: 20,
    justifyContent: "center",
    alignItems: "center",
  },
  switcherText: { fontSize: 14, fontWeight: "600" },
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
  noResults: { padding: 12, fontSize: 14, textAlign: "center" },
  quickAddRow: { flexDirection: "row", alignItems: "center", gap: 8 },
  quickAddInput: { flex: 1 },
  previewBox: {
    padding: 10,
    borderRadius: 8,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 4,
  },
  previewText: { fontSize: 13 },
  assumedWarning: { fontSize: 12, fontWeight: "600" },
  bulkToolbar: {
    padding: 12,
    borderRadius: 10,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 8,
  },
  bulkCount: { fontSize: 14, fontWeight: "600" },
  eventWrapper: {
    marginHorizontal: 16,
    marginVertical: 4,
    borderRadius: 10,
    borderLeftWidth: 4,
    overflow: "hidden",
  },
  readOnlyEvent: { opacity: 0.8 },
  eventTouch: {
    flexDirection: "row",
    alignItems: "center",
    paddingHorizontal: 12,
    paddingVertical: 10,
    gap: 8,
  },
  eventContent: { flex: 1, gap: 3 },
  eventTitle: { fontSize: 15, fontWeight: "600" },
  eventMeta: { fontSize: 13 },
  eventBadges: { fontSize: 12, fontWeight: "500" },
});
