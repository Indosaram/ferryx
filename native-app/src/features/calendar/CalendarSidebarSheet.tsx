import { StyleSheet, View } from "react-native";

import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { Touch } from "../../ui/Touch";
import { type CalendarExternalViews, DEFAULT_EVENT_COLOR, tr } from "./calendarUtils";
import type { CalendarAccount, CalendarEvent, CalendarInfo, WeekStart } from "./types";

export interface CalendarSidebarContentProps {
  readonly date: Date;
  readonly onSelectDate: (date: Date) => void;
  readonly accounts: readonly CalendarAccount[];
  readonly calendars: readonly CalendarInfo[];
  readonly activeCalendarIds: ReadonlySet<string>;
  readonly readOnlyCalendarIds: ReadonlySet<string>;
  readonly effectiveAccountId: string;
  readonly reauthRequired: boolean;
  readonly events: readonly CalendarEvent[];
  readonly weekStartsOn: WeekStart;
  readonly isOffline: boolean;
  readonly togglingCalendarId: string | null;
  readonly onToggleCalendar: (calendar: CalendarInfo) => void;
  readonly language: "en" | "ko";
  readonly externalViews?: Pick<CalendarExternalViews, "renderMiniCalendar" | "renderTodayPanel">;
}

export interface CalendarSidebarSheetProps extends CalendarSidebarContentProps {
  readonly visible: boolean;
  readonly onClose: () => void;
}

/**
 * Sidebar content shown inline on desktop (>= 1024px) or inside a Sheet on narrower screens.
 */
export function CalendarSidebarContent({
  date,
  onSelectDate,
  accounts,
  calendars,
  activeCalendarIds,
  readOnlyCalendarIds,
  effectiveAccountId,
  reauthRequired,
  events,
  weekStartsOn,
  isOffline,
  togglingCalendarId,
  onToggleCalendar,
  language,
  externalViews,
}: CalendarSidebarContentProps) {
  useTheme();
  const accountIds = new Set(accounts.map((acc) => acc.id));
  const orphanCalendars = calendars.filter((cal) => !accountIds.has(cal.account_id));

  const renderCalendarRow = (cal: CalendarInfo) => {
    const active = activeCalendarIds.has(cal.id);
    const readOnly = Boolean(
      cal.read_only ||
        readOnlyCalendarIds.has(cal.id) ||
        (cal.google_calendar_id && readOnlyCalendarIds.has(cal.google_calendar_id)),
    );
    const color = cal.color || DEFAULT_EVENT_COLOR;
    const busy = togglingCalendarId === cal.id;
    const statusLabel = active
      ? tr(language, "Shown", "표시됨")
      : tr(language, "Hidden", "숨김");
    const roLabel = readOnly ? `, ${tr(language, "Read-only", "읽기 전용")}` : "";

    return (
      <Touch
        key={cal.id}
        testID={`calendar-filter-${cal.id}`}
        accessibilityRole="checkbox"
        accessibilityLabel={`${cal.summary}, ${statusLabel}${roLabel}`}
        accessibilityState={{ checked: active, disabled: busy || isOffline, busy }}
        disabled={busy || isOffline}
        onPress={() => onToggleCalendar(cal)}
        style={[styles.calRow, (busy || isOffline) && styles.disabled]}
      >
        <View
          style={[
            styles.swatch,
            {
              backgroundColor: active ? color : "transparent",
              borderColor: color,
            },
          ]}
        />
        <Text
          variant="secondary"
          color="text"
          style={[styles.calName, !active && styles.inactiveText]}
        >
          {cal.summary}
        </Text>
        {readOnly ? (
          <Text
            variant="caption"
            color="textSecondary"
            accessibilityLabel={tr(language, "Read-only calendar", "읽기 전용 캘린더")}
          >
            {tr(language, "Read-only", "읽기 전용")}
          </Text>
        ) : null}
      </Touch>
    );
  };

  return (
    <View style={styles.container} testID="calendar-sidebar">
      {externalViews?.renderMiniCalendar
        ? externalViews.renderMiniCalendar({
            value: date,
            onChange: onSelectDate,
            events,
            weekStartsOn,
          })
        : null}

      {calendars.length > 0 ? (
        <View style={styles.section}>
          <Text
            variant="caption"
            color="textSecondary"
            accessibilityRole="header"
            style={styles.sectionTitle}
          >
            {tr(language, "Calendars", "캘린더")}
          </Text>

          {accounts.map((acc) => {
            const accCalendars = calendars.filter((c) => c.account_id === acc.id);
            if (accCalendars.length === 0) return null;
            const isReauth = reauthRequired && acc.id === effectiveAccountId;
            return (
              <View key={acc.id} style={styles.accountGroup}>
                <View style={styles.accountHeader}>
                  <Text variant="caption" color="textSecondary" style={styles.accountEmail}>
                    {acc.email}
                  </Text>
                  {isReauth ? (
                    <Status
                      kind="waiting"
                      label={tr(language, "Reauth required", "재인증 필요")}
                    />
                  ) : null}
                </View>
                {accCalendars.map(renderCalendarRow)}
              </View>
            );
          })}

          {orphanCalendars.length > 0 ? (
            <View style={styles.accountGroup} testID="calendar-orphan-group">
              {orphanCalendars.map(renderCalendarRow)}
            </View>
          ) : null}
        </View>
      ) : null}

      <RowGroup title={tr(language, "Legend", "범례")}>
        <Row
          title={tr(language, "Meeting", "회의")}
          value={tr(language, "Standard", "일반")}
        />
        <Row
          title={tr(language, "Focus", "집중 시간")}
          status={{ kind: "working", label: tr(language, "Focus", "집중") }}
        />
        <Row
          title={tr(language, "Out of office", "부재중")}
          status={{ kind: "waiting", label: tr(language, "OOO", "부재중") }}
        />
      </RowGroup>

      {externalViews?.renderTodayPanel
        ? externalViews.renderTodayPanel({
            events,
            onNavigateDate: onSelectDate,
          })
        : null}
    </View>
  );
}

export function CalendarSidebarSheet({
  visible,
  onClose,
  ...contentProps
}: CalendarSidebarSheetProps) {
  if (!visible) return null;
  return (
    <Sheet
      title={tr(contentProps.language, "Calendars & Filters", "캘린더 및 필터")}
      onClose={onClose}
      scrolls
    >
      <Screen testID="calendar-sidebar-sheet">
        <CalendarSidebarContent {...contentProps} />
      </Screen>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  container: { gap: 16, paddingHorizontal: 16, paddingBottom: 24 },
  section: { gap: 10 },
  sectionTitle: { fontWeight: "600" },
  accountGroup: { gap: 4 },
  accountHeader: {
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 8,
    paddingVertical: 4,
  },
  accountEmail: { fontWeight: "500" },
  calRow: {
    minHeight: 44,
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
    paddingVertical: 8,
    paddingHorizontal: 8,
    borderRadius: 8,
  },
  swatch: { width: 14, height: 14, borderRadius: 4, borderWidth: 2 },
  calName: { flex: 1 },
  inactiveText: { textDecorationLine: "line-through", opacity: 0.6 },
  disabled: { opacity: 0.45 },
});
