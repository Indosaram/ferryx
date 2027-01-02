import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { AccessibilityInfo, StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Icon } from "../../ui/Icon";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { Row } from "../../ui/Row";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space, TOUCH } from "../../ui/tokens";
import { Touch } from "../../ui/Touch";
import { SwipeableRow } from "./SwipeableRow";
import type {
  CollapsedSectionMap,
  MailSender,
  MailSummary,
  SmartInboxScreenProps,
  SmartInboxStrings,
  SmartSectionKey,
} from "./types";

const SECTION_ORDER: readonly SmartSectionKey[] = [
  "pinned",
  "personal",
  "notification",
  "newsletter",
  "promotion",
] as const;

const DEFAULT_COLLAPSED: CollapsedSectionMap = {
  newsletter: true,
  promotion: true,
};

const UNIQUE_SENDER_CAP = 3;

const DEFAULT_STRINGS: SmartInboxStrings = {
  loading: "Loading inbox",
  loadingSlow: "Still loading your inbox.",
  emptyTitle: "Inbox is clear",
  emptyMessage: "No messages to show right now.",
  errorFallback: "Could not load your inbox.",
  retry: "Retry",
  offlineNotice: "You are offline. Showing saved messages.",
  done: "Done",
  unread: "unread",
  archive: "Archive",
  deleteLabel: "Delete",
  markRead: "Mark read",
  markUnread: "Mark unread",
  sections: {
    pinned: "Pinned",
    personal: "Priority",
    notification: "Notifications",
    newsletter: "Newsletters",
    promotion: "Promotions",
  },
  sectionHeaderA11y: (label, total, unread, expanded) =>
    `${label}, ${total} messages${unread > 0 ? `, ${unread} unread` : ""}, ${expanded ? "expanded" : "collapsed"}`,
  doneA11y: (label, count) => `Archive all ${count} messages in ${label}`,
  movedFocusA11y: (subject, sectionLabel) => `${subject} moved to ${sectionLabel}`,
};

interface SmartSectionGroup {
  readonly key: SmartSectionKey;
  readonly emails: readonly MailSummary[];
  readonly unreadCount: number;
}

type SmartInboxListItem =
  | {
      readonly kind: "header";
      readonly id: string;
      readonly section: SmartSectionGroup;
      readonly isOpen: boolean;
      readonly uniqueSenders: readonly MailSender[];
    }
  | {
      readonly kind: "email";
      readonly id: string;
      readonly sectionKey: SmartSectionKey;
      readonly email: MailSummary;
    };

export function groupSmartInboxEmails(
  emails: readonly MailSummary[],
  pinnedIds?: ReadonlySet<string>,
): readonly SmartSectionGroup[] {
  const buckets: Record<SmartSectionKey, MailSummary[]> = {
    pinned: [],
    personal: [],
    notification: [],
    newsletter: [],
    promotion: [],
  };

  for (const email of emails) {
    if (email.is_pinned || pinnedIds?.has(email.id)) {
      buckets.pinned.push(email);
      continue;
    }
    const category = (email.smart_category ?? "personal").toLowerCase();
    if (category === "notification" || category === "newsletter" || category === "promotion") {
      buckets[category].push(email);
    } else {
      buckets.personal.push(email);
    }
  }

  const ordered: SmartSectionGroup[] = [];
  for (const key of SECTION_ORDER) {
    const sectionEmails = buckets[key];
    if (sectionEmails.length === 0) continue;
    let unreadCount = 0;
    for (const item of sectionEmails) {
      if (item.is_unread) unreadCount += 1;
    }
    ordered.push({ key, emails: sectionEmails, unreadCount });
  }
  return ordered;
}

export function collectUniqueSenders(emails: readonly MailSummary[], limit: number): readonly MailSender[] {
  const seen = new Set<string>();
  const result: MailSender[] = [];
  for (const email of emails) {
    const key = email.sender.email.toLowerCase();
    if (seen.has(key)) continue;
    seen.add(key);
    result.push(email.sender);
    if (result.length >= limit) break;
  }
  return result;
}

function senderInitial(sender: MailSender): string {
  const source = (sender.name?.trim() || sender.email.trim() || "?").toUpperCase();
  return source.slice(0, 1);
}

/**
 * Smart Inbox screen grouping messages into 5 collapsible sections.
 * Fixes contract defects:
 * - Guards "Done" against double-taps per section while archiving is in flight.
 * - Supports externally persisted `initialCollapsed` / `onCollapsedChange`.
 */
export function SmartInboxScreen({
  emails,
  pinnedIds,
  loading,
  loadingSlow = false,
  refreshing = false,
  error,
  offline = false,
  density = "default",
  initialCollapsed,
  onCollapsedChange,
  onPressEmail,
  onArchiveSection,
  onSwipeLeft,
  onSwipeRight,
  swipeLeftAction = "archive",
  swipeRightAction = "read",
  onRefresh,
  onRetry,
  focusedEmailId,
  icons,
  strings: stringOverrides,
  testID = "smart-inbox-screen",
}: SmartInboxScreenProps) {
  const { colors } = useTheme();
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= LARGE_TEXT;

  const say: SmartInboxStrings = useMemo(
    () => ({
      ...DEFAULT_STRINGS,
      ...stringOverrides,
      sections: { ...DEFAULT_STRINGS.sections, ...stringOverrides?.sections },
    }),
    [stringOverrides],
  );

  const [collapsed, setCollapsed] = useState<CollapsedSectionMap>(() => ({
    ...DEFAULT_COLLAPSED,
    ...initialCollapsed,
  }));
  const [archivingSections, setArchivingSections] = useState<ReadonlySet<SmartSectionKey>>(() => new Set());
  const archivingRef = useRef<Set<SmartSectionKey>>(new Set());

  const sections = useMemo(() => groupSmartInboxEmails(emails, pinnedIds), [emails, pinnedIds]);

  // CHECK: Contract specifies DOM focus handoff (`next?.focus({ preventScroll })`) when pinning moves
  // a focused row to another section. Native has no DOM `.focus()`, so we announce the section move
  // to screen readers when `focusedEmailId` changes section.
  const prevFocusedSectionRef = useRef<SmartSectionKey | null>(null);
  useEffect(() => {
    if (!focusedEmailId) {
      prevFocusedSectionRef.current = null;
      return;
    }
    let currentSection: SmartSectionKey | null = null;
    let subject = "";
    for (const section of sections) {
      const match = section.emails.find((e) => e.id === focusedEmailId);
      if (match) {
        currentSection = section.key;
        subject = match.subject;
        break;
      }
    }
    if (currentSection && prevFocusedSectionRef.current && prevFocusedSectionRef.current !== currentSection) {
      AccessibilityInfo.announceForAccessibility(say.movedFocusA11y(subject, say.sections[currentSection]));
    }
    prevFocusedSectionRef.current = currentSection;
  }, [focusedEmailId, sections, say]);

  const toggleSection = useCallback(
    (key: SmartSectionKey) => {
      setCollapsed((prev) => {
        const next: CollapsedSectionMap = { ...prev, [key]: !prev[key] };
        onCollapsedChange?.(next);
        return next;
      });
    },
    [onCollapsedChange],
  );

  const handleArchiveSection = useCallback(
    async (section: SmartSectionGroup) => {
      if (!onArchiveSection || section.key === "pinned") return;
      if (archivingRef.current.has(section.key)) return;
      archivingRef.current.add(section.key);
      setArchivingSections(new Set(archivingRef.current));
      try {
        await onArchiveSection(
          section.key,
          section.emails.map((item) => item.id),
        );
      } finally {
        archivingRef.current.delete(section.key);
        setArchivingSections(new Set(archivingRef.current));
      }
    },
    [onArchiveSection],
  );

  const listItems = useMemo<readonly SmartInboxListItem[]>(() => {
    const items: SmartInboxListItem[] = [];
    for (const section of sections) {
      const isOpen = !collapsed[section.key];
      items.push({
        kind: "header",
        id: `section-${section.key}`,
        section,
        isOpen,
        uniqueSenders: isOpen ? [] : collectUniqueSenders(section.emails, UNIQUE_SENDER_CAP),
      });
      if (isOpen) {
        for (const email of section.emails) {
          items.push({
            kind: "email",
            id: `email-${email.id}`,
            sectionKey: section.key,
            email,
          });
        }
      }
    }
    return items;
  }, [sections, collapsed]);

  // CHECK: Contract lists web virtualizer pixel estimates (header 36px, row 116px mobile / 62px compact / 82px default,
  // JSDOM fallback 30 items). Shared `List` (`LegendList`) accepts a single `estimatedItemSize` and measures dynamically.
  const estimatedItemSize = largeText ? 140 : density === "compact" ? 68 : 96;

  if (loading && emails.length === 0) {
    return (
      <View testID={`${testID}-loading`} style={styles.fill}>
        {offline ? (
          <View style={styles.banner}>
            <Status kind="offline" label={say.offlineNotice} />
          </View>
        ) : null}
        <Loading
          label={say.loading}
          slow={loadingSlow && onRetry ? { message: say.loadingSlow, onRetry } : undefined}
        />
      </View>
    );
  }

  if (error && emails.length === 0) {
    return (
      <View testID={`${testID}-error`} style={styles.errorContainer}>
        <ErrorNote
          message={error || say.errorFallback}
          action={onRetry ? { label: say.retry, onPress: onRetry } : undefined}
        />
      </View>
    );
  }

  const headerElement =
    offline || error ? (
      <View style={styles.banners}>
        {offline ? (
          <View testID={`${testID}-offline`} style={styles.banner}>
            <Status kind="offline" label={say.offlineNotice} />
          </View>
        ) : null}
        {error ? (
          <ErrorNote
            message={error}
            action={onRetry ? { label: say.retry, onPress: onRetry } : undefined}
          />
        ) : null}
      </View>
    ) : undefined;

  return (
    <List<SmartInboxListItem>
      testID={testID}
      data={listItems}
      keyOf={(item) => item.id}
      estimatedItemSize={estimatedItemSize}
      header={headerElement}
      empty={<EmptyState title={say.emptyTitle} message={say.emptyMessage} action={onRetry ? { label: say.retry, onPress: onRetry } : undefined} />}
      onRefresh={onRefresh}
      refreshing={refreshing}
      renderItem={(item) => {
        if (item.kind === "header") {
          const { section, isOpen, uniqueSenders } = item;
          const label = say.sections[section.key];
          const isArchiving = archivingSections.has(section.key);
          const sectionIcon = icons?.[section.key] ?? "more";
          return (
            <View
              testID={`smart-section-${section.key}`}
              style={[
                styles.sectionHeader,
                largeText && styles.sectionHeaderStacked,
                { borderBottomColor: colors.border },
              ]}
            >
              <Touch
                testID={`smart-section-toggle-${section.key}`}
                accessibilityRole="button"
                accessibilityLabel={say.sectionHeaderA11y(label, section.emails.length, section.unreadCount, isOpen)}
                accessibilityState={{ expanded: isOpen }}
                onPress={() => toggleSection(section.key)}
                style={styles.sectionToggle}
              >
                <View style={isOpen ? styles.chevronOpen : undefined}>
                  <Icon name="chevron" size={14} color="textSecondary" />
                </View>
                <Icon name={sectionIcon} size={18} color="textSecondary" />
                <View style={styles.sectionTitleWrap}>
                  <Text variant="headline" numberOfLines={largeText ? 2 : 1}>
                    {label}
                  </Text>
                  <Text variant="caption" color="textSecondary" style={styles.countText}>
                    {section.emails.length}
                    {section.unreadCount > 0 ? ` · ${section.unreadCount} ${say.unread}` : ""}
                  </Text>
                </View>
                {!isOpen && uniqueSenders.length > 0 ? (
                  <View
                    testID={`smart-section-avatars-${section.key}`}
                    style={styles.avatars}
                    importantForAccessibility="no-hide-descendants"
                  >
                    {uniqueSenders.map((sender) => (
                      <View
                        key={sender.email.toLowerCase()}
                        style={[styles.avatar, { backgroundColor: colors.control, borderColor: colors.border }]}
                      >
                        <Text variant="caption" color="text">
                          {senderInitial(sender)}
                        </Text>
                      </View>
                    ))}
                  </View>
                ) : null}
              </Touch>

              {onArchiveSection && section.key !== "pinned" ? (
                <Button
                  testID={`smart-section-done-${section.key}`}
                  kind="plain"
                  label={say.done}
                  busy={isArchiving}
                  disabled={offline || isArchiving}
                  onPress={() => void handleArchiveSection(section)}
                />
              ) : null}
            </View>
          );
        }

        const { email } = item;
        const senderLabel = email.sender.name?.trim() || email.sender.email;
        const row = (
          <Row
            testID={`smart-email-${email.id}`}
            overline={senderLabel}
            title={email.subject}
            detail={email.snippet}
            value={email.receivedAtLabel}
            status={email.is_unread ? { kind: "waiting", label: say.unread } : undefined}
            onPress={() => onPressEmail(email)}
            opens
          />
        );

        return (
          <SwipeableRow
            testID={`smart-swipe-${email.id}`}
            disabled={offline}
            onSwipeLeft={onSwipeLeft ? () => void onSwipeLeft(email) : undefined}
            onSwipeRight={onSwipeRight ? () => void onSwipeRight(email) : undefined}
            leftAction={swipeLeftAction}
            rightAction={swipeRightAction}
            leftLabel={swipeLeftAction === "delete" ? say.deleteLabel : say.archive}
            rightLabel={swipeRightAction === "unread" ? say.markUnread : say.markRead}
            leftIcon={swipeLeftAction === "delete" ? icons?.delete : icons?.archive}
            rightIcon={swipeRightAction === "unread" ? icons?.markUnread : icons?.markRead}
          >
            {row}
          </SwipeableRow>
        );
      }}
    />
  );
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  errorContainer: { flex: 1, justifyContent: "center", paddingVertical: space.xl },
  banners: { gap: space.s, paddingBottom: space.s },
  banner: { paddingHorizontal: space.l, paddingTop: space.s },
  sectionHeader: {
    minHeight: TOUCH,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingLeft: space.l,
    paddingRight: space.s,
    paddingVertical: space.xs,
    borderBottomWidth: StyleSheet.hairlineWidth,
    gap: space.s,
  },
  sectionHeaderStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  sectionToggle: {
    flex: 1,
    minHeight: TOUCH,
    flexDirection: "row",
    alignItems: "center",
    gap: space.s,
  },
  chevronOpen: {
    transform: [{ rotate: "90deg" }],
  },
  sectionTitleWrap: {
    flex: 1,
    gap: 2,
  },
  countText: {
    fontVariant: ["tabular-nums"],
  },
  avatars: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.xs,
  },
  avatar: {
    width: 24,
    height: 24,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    alignItems: "center",
    justifyContent: "center",
  },
});
