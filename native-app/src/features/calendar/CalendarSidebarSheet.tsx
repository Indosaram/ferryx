import { StyleSheet, Text, View } from "react-native";

import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Touch } from "../../ui/Touch";
import { DEFAULT_EVENT_COLOR, tr } from "./calendarUtils";
import type {
  CalendarItem,
  CalendarSidebarContentProps,
  CalendarSidebarSheetProps,
} from "./types";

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
  palette,
}: CalendarSidebarContentProps) {
  const accountIds = new Set(accounts.map((acc) => acc.id));
  // CHECK: Fixes Defect #13 — renders calendars even when `accounts` is empty or omits an account_id.
  const orphanCalendars = calendars.filter((cal) => !accountIds.has(cal.account_id));

  const renderCalendarRow = (cal: CalendarItem) => {
    const active = activeCalendarIds.has(cal.id);
    const readOnly = Boolean(cal.read_only || readOnlyCalendarIds.has(cal.id));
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
          style={[
            styles.calName,
            { color: palette.text },
            !active && styles.inactiveText,
          ]}
        >
          {cal.summary}
        </Text>
        {readOnly ? (
          <Text
            style={[styles.badgeText, { color: palette.textSecondary }]}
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
            accessibilityRole="header"
            style={[styles.sectionTitle, { color: palette.textSecondary }]}
          >
            {tr(language, "Calendars", "캘린더")}
          </Text>

          {accounts.map((acc) => {
            const accCalendars = calendars.filter((c) => c.account_id === acc.id);
            if (accCalendars.length === 0) return null;
            // CHECK: Fixes Defect #14 — compares against `effectiveAccountId` instead of raw `accountId`.
            const isReauth = reauthRequired && acc.id === effectiveAccountId;
            return (
              <View key={acc.id} style={styles.accountGroup}>
                <View style={styles.accountHeader}>
                  <Text style={[styles.accountEmail, { color: palette.textSecondary }]}>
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
  sectionTitle: { fontSize: 13, fontWeight: "600" },
  accountGroup: { gap: 4 },
  accountHeader: {
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 8,
    paddingVertical: 4,
  },
  accountEmail: { fontSize: 13, fontWeight: "500" },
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
  calName: { flex: 1, fontSize: 15 },
  inactiveText: { textDecorationLine: "line-through", opacity: 0.6 },
  badgeText: { fontSize: 12 },
  disabled: { opacity: 0.45 },
});
