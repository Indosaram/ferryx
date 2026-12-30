import { useLayoutEffect, useMemo, useRef, useState, type FocusEvent, type ReactNode, type RefObject } from "react";
import { measureElement, useVirtualizer } from "@tanstack/react-virtual";
import {
  Bell,
  CheckCheck,
  ChevronDown,
  ChevronRight,
  Newspaper,
  Pin,
  Tag,
  User,
} from "lucide-react";
import { useTranslation } from "react-i18next";
import type { EmailSummary } from "../../types";
import { Avatar } from "../ui/Avatar";

export type SmartSectionKey = "pinned" | "personal" | "notification" | "newsletter" | "promotion";

interface SmartSectionGroup {
  key: SmartSectionKey;
  label: string;
  icon: typeof Pin;
  emails: EmailSummary[];
  defaultExpanded: boolean;
  unreadCount: number;
  uniqueSenders: EmailSummary[];
}

export interface SmartInboxListProps {
  emails: EmailSummary[];
  pinnedIds?: Set<string>;
  renderRow: (email: EmailSummary, index: number) => ReactNode;
  onArchiveSection?: (sectionKey: SmartSectionKey, emailIds: string[]) => void;
  /** Optional outer scroll container (passed by EmailList) for @tanstack/react-virtual. */
  scrollParentRef?: RefObject<HTMLDivElement | null>;
  density?: "compact" | "comfortable" | "spacious";
  isMobile?: boolean;
}

type SmartInboxFlatItem =
  | {
      type: "header";
      key: string;
      section: SmartSectionGroup;
      isOpen: boolean;
    }
  | {
      type: "email";
      key: string;
      sectionKey: SmartSectionKey;
      email: EmailSummary;
      flatIndex: number;
    };

const HEADER_ESTIMATE_HEIGHT = 36;
const JSDOM_FALLBACK_VISIBLE_ITEMS = 24;

function collectSectionMeta(emails: readonly EmailSummary[]): {
  unreadCount: number;
  uniqueSenders: EmailSummary[];
} {
  let unreadCount = 0;
  const seenSenders = new Set<string>();
  const uniqueSenders: EmailSummary[] = [];
  for (const email of emails) {
    if (!email.is_read) unreadCount++;
    if (uniqueSenders.length < 3 && !seenSenders.has(email.from_address)) {
      seenSenders.add(email.from_address);
      uniqueSenders.push(email);
    }
  }
  return { unreadCount, uniqueSenders };
}

export function groupSmartInboxEmails(
  emails: EmailSummary[],
  pinnedIds?: Set<string>,
): Record<SmartSectionKey, EmailSummary[]> {
  const groups: Record<SmartSectionKey, EmailSummary[]> = {
    pinned: [],
    personal: [],
    notification: [],
    newsletter: [],
    promotion: [],
  };

  for (const email of emails) {
    if (email.is_pinned || pinnedIds?.has(email.id)) {
      groups.pinned.push(email);
      continue;
    }
    const cat = (email.smart_category ?? "personal").toLowerCase();
    if (cat === "notification") groups.notification.push(email);
    else if (cat === "newsletter") groups.newsletter.push(email);
    else if (cat === "promotion") groups.promotion.push(email);
    else groups.personal.push(email);
  }
  return groups;
}

export function SmartInboxList({
  emails,
  pinnedIds,
  renderRow,
  onArchiveSection,
  scrollParentRef,
  density,
  isMobile,
}: SmartInboxListProps) {
  const { t } = useTranslation();
  const [collapsed, setCollapsed] = useState<Partial<Record<SmartSectionKey, boolean>>>({
    newsletter: true,
    promotion: true,
  });

  const sections = useMemo<SmartSectionGroup[]>(() => {
    const grouped = groupSmartInboxEmails(emails, pinnedIds);
    const ordered: Array<Omit<SmartSectionGroup, "unreadCount" | "uniqueSenders">> = [
      {
        key: "pinned",
        label: t("smartInbox.pinned", "Pinned"),
        icon: Pin,
        emails: grouped.pinned,
        defaultExpanded: true,
      },
      {
        key: "personal",
        label: t("smartInbox.priority", "Priority"),
        icon: User,
        emails: grouped.personal,
        defaultExpanded: true,
      },
      {
        key: "notification",
        label: t("smartInbox.notifications", "Notifications"),
        icon: Bell,
        emails: grouped.notification,
        defaultExpanded: true,
      },
      {
        key: "newsletter",
        label: t("smartInbox.newsletters", "Newsletters"),
        icon: Newspaper,
        emails: grouped.newsletter,
        defaultExpanded: false,
      },
      {
        key: "promotion",
        label: t("smartInbox.promotions", "Promotions"),
        icon: Tag,
        emails: grouped.promotion,
        defaultExpanded: false,
      },
    ];
    const active: SmartSectionGroup[] = [];
    for (const section of ordered) {
      if (section.emails.length === 0) continue;
      const { unreadCount, uniqueSenders } = collectSectionMeta(section.emails);
      active.push({ ...section, unreadCount, uniqueSenders });
    }
    return active;
  }, [emails, pinnedIds, t]);

  const flatItems = useMemo<SmartInboxFlatItem[]>(() => {
    const items: SmartInboxFlatItem[] = [];
    let flatIndex = 0;
    for (const section of sections) {
      const isCollapsed = collapsed[section.key] ?? !section.defaultExpanded;
      const isOpen = !isCollapsed;
      items.push({
        type: "header",
        key: `section:${section.key}`,
        section,
        isOpen,
      });
      if (isOpen) {
        for (const email of section.emails) {
          items.push({
            type: "email",
            key: `email:${section.key}:${email.id}`,
            sectionKey: section.key,
            email,
            flatIndex: flatIndex++,
          });
        }
      }
    }
    return items;
  }, [sections, collapsed]);

  // Pinning moves a mail to another section, which mounts a new row for it: when the old row held
  // focus, hand it to the new row, or to the section's header while that section is collapsed.
  const listRef = useRef<HTMLDivElement>(null);
  const focusedRowRef = useRef<HTMLElement | null>(null);
  // The row's context menu reports here as well: React events pass through its portal.
  const usedPointerRef = useRef(false);
  const trackFocusedRow = (event: FocusEvent<HTMLDivElement>) => {
    focusedRowRef.current = event.target.closest<HTMLElement>("[data-email-row-id]");
  };

  const estimatedRowHeight = isMobile ? 116 : density === "compact" ? 62 : 82;

  const virtualizer = useVirtualizer({
    count: flatItems.length,
    getScrollElement: () => scrollParentRef?.current ?? listRef.current,
    estimateSize: (index) =>
      flatItems[index]?.type === "header" ? HEADER_ESTIMATE_HEIGHT : estimatedRowHeight,
    initialRect: { width: 0, height: 600 },
    overscan: 5,
    getItemKey: (index) => flatItems[index]?.key ?? index,
    measureElement: (element, entry, instance) =>
      element.getClientRects().length > 0
        ? measureElement(element, entry, instance)
        : instance.options.estimateSize(Number((element as HTMLElement).dataset.index ?? 0)),
  });

  useLayoutEffect(() => {
    const focusedRow = focusedRowRef.current;
    if (!focusedRow || focusedRow.isConnected) return;
    focusedRowRef.current = null;
    if (document.activeElement !== document.body) return;
    const emailId = focusedRow.dataset.emailRowId;
    const section = sections.find((candidate) => candidate.emails.some((email) => email.id === emailId));
    if (!section) return;
    const targetFlatIndex = flatItems.findIndex(
      (item) =>
        (item.type === "email" && item.email.id === emailId) ||
        (item.type === "header" && item.section.key === section.key),
    );
    if (targetFlatIndex >= 0 && !usedPointerRef.current) {
      virtualizer.scrollToIndex(targetFlatIndex, { align: "auto" });
    }
    const rows = listRef.current?.querySelectorAll<HTMLElement>("[data-email-row-id]") ?? [];
    const next =
      Array.from(rows).find((row) => row.dataset.emailRowId === emailId) ??
      listRef.current?.querySelector<HTMLElement>(`[data-smart-section-header="${section.key}"] button`);
    // A click must not scroll the list away from the pointer; the keyboard needs to see its focus.
    next?.focus({ preventScroll: usedPointerRef.current });
  }, [sections, flatItems, virtualizer]);

  const toggleSection = (key: SmartSectionKey, currentOpen: boolean) => {
    setCollapsed((prev) => ({ ...prev, [key]: currentOpen }));
  };

  const virtualItems = virtualizer.getVirtualItems();

  const renderFlatItem = (item: SmartInboxFlatItem) => {
    if (item.type === "header") {
      const { section, isOpen } = item;
      const Icon = section.icon;
      return (
        <div
          data-smart-section={section.key}
          data-smart-section-header={section.key}
          className="flex items-center gap-2 border-b border-border/60 bg-background/95 px-3 py-1.5 backdrop-blur-sm"
        >
          <button
            type="button"
            onClick={() => toggleSection(section.key, isOpen)}
            aria-expanded={isOpen}
            className="flex min-w-0 flex-1 items-center gap-2 text-left text-xs font-medium text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring rounded"
          >
            {isOpen ? (
              <ChevronDown className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
            ) : (
              <ChevronRight className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
            )}
            <Icon className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
            <span className="truncate">{section.label}</span>
            <span className="inline-flex h-4 min-w-4 items-center justify-center rounded-full bg-secondary px-1.5 text-[11px] font-medium tabular-nums text-foreground">
              {section.emails.length}
            </span>
            {section.unreadCount > 0 && (
              <span className="text-[11px] tabular-nums text-muted-foreground">
                · {section.unreadCount} {t("smartInbox.unread", "unread")}
              </span>
            )}
            {!isOpen && section.uniqueSenders.length > 0 && (
              <span className="ml-auto flex -space-x-1.5 pr-1">
                {section.uniqueSenders.map((sender) => (
                  <Avatar
                    key={sender.id}
                    name={sender.from_name ?? sender.from_address}
                    email={sender.from_address}
                    size="sm"
                    className="h-5 w-5 text-[10px] ring-1 ring-background"
                  />
                ))}
              </span>
            )}
          </button>
          {onArchiveSection && section.key !== "pinned" && (
            <button
              type="button"
              onClick={() =>
                onArchiveSection(
                  section.key,
                  section.emails.map((e) => e.id),
                )
              }
              title={t("smartInbox.archiveAll", "Archive all in section")}
              aria-label={t("smartInbox.archiveSectionLabel", {
                section: section.label,
                defaultValue: "Archive all {{section}}",
              })}
              className="mail-pressable inline-flex h-6 items-center gap-1 rounded px-1.5 text-[11px] font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <CheckCheck className="h-3.5 w-3.5" aria-hidden="true" />
              <span>{t("smartInbox.done", "Done")}</span>
            </button>
          )}
        </div>
      );
    }

    return (
      <div data-smart-section={item.sectionKey} className="border-b border-border/50">
        {renderRow(item.email, item.flatIndex)}
      </div>
    );
  };

  // Safe fallback for zero-height test containers (e.g. jsdom without ResizeObserver dimensions)
  const useFallback = virtualItems.length === 0 && flatItems.length > 0;

  return (
    <div
      ref={listRef}
      data-testid="smart-inbox-list"
      className="w-full"
      onFocus={trackFocusedRow}
      onBlur={() => { focusedRowRef.current = null; }}
      onPointerDownCapture={() => { usedPointerRef.current = true; }}
      onKeyDownCapture={() => { usedPointerRef.current = false; }}
    >
      {useFallback ? (
        <div className="divide-y divide-border/50">
          {flatItems.slice(0, JSDOM_FALLBACK_VISIBLE_ITEMS).map((item) => (
            <div key={item.key}>{renderFlatItem(item)}</div>
          ))}
        </div>
      ) : (
        <div
          style={{
            height: virtualizer.getTotalSize(),
            width: "100%",
            position: "relative",
            willChange: "transform",
          }}
        >
          {virtualItems.map((virtualRow) => {
            const item = flatItems[virtualRow.index];
            if (!item) return null;
            return (
              <div
                key={item.key}
                data-index={virtualRow.index}
                ref={virtualizer.measureElement}
                style={{
                  position: "absolute",
                  top: 0,
                  left: 0,
                  width: "100%",
                  transform: `translateY(${virtualRow.start}px)`,
                }}
              >
                {renderFlatItem(item)}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
