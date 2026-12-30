import {
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type ReactNode,
  type RefObject,
} from "react";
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
  unreadCount: number;
  defaultExpanded: boolean;
}

export interface SmartInboxListProps {
  emails: EmailSummary[];
  pinnedIds?: Set<string>;
  renderRow: (email: EmailSummary, index: number) => ReactNode;
  onArchiveSection?: (sectionKey: SmartSectionKey, emailIds: string[]) => void;
  /** Optional outer scroll container (passed by EmailList) for @tanstack/react-virtual. */
  scrollElementRef?: RefObject<HTMLDivElement | null>;
  /** Alias for scrollElementRef. */
  scrollParentRef?: RefObject<HTMLDivElement | null>;
  estimateRowHeight?: number;
  density?: "compact" | "comfortable" | "spacious";
  isMobile?: boolean;
}

/** Collect up to `limit` emails with distinct `from_address` values in O(k) time (early exit). */
export function collectUniqueSenders(
  emails: readonly EmailSummary[],
  limit = 3,
): EmailSummary[] {
  if (limit <= 0 || emails.length === 0) return [];
  const seen = new Set<string>();
  const out: EmailSummary[] = [];
  for (let i = 0; i < emails.length; i++) {
    const email = emails[i];
    if (!seen.has(email.from_address)) {
      seen.add(email.from_address);
      out.push(email);
      if (out.length === limit) break;
    }
  }
  return out;
}

function countUnread(emails: readonly EmailSummary[]): number {
  let count = 0;
  for (let i = 0; i < emails.length; i++) {
    if (!emails[i].is_read) count++;
  }
  return count;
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

type SmartInboxVirtualItem =
  | {
      kind: "header";
      key: string;
      section: SmartSectionGroup;
      isOpen: boolean;
      uniqueSenders: EmailSummary[];
    }
  | {
      kind: "email";
      key: string;
      sectionKey: SmartSectionKey;
      email: EmailSummary;
      flatIndex: number;
    };

const SECTION_HEADER_ESTIMATE_PX = 36;
const JSDOM_FALLBACK_VISIBLE_ITEMS = 30;

export function SmartInboxList({
  emails,
  pinnedIds,
  renderRow,
  onArchiveSection,
  scrollElementRef,
  scrollParentRef,
  estimateRowHeight,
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
    const ordered: Array<Omit<SmartSectionGroup, "unreadCount">> = [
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
      active.push({ ...section, unreadCount: countUnread(section.emails) });
    }
    return active;
  }, [emails, pinnedIds, t]);

  const flatItems = useMemo<SmartInboxVirtualItem[]>(() => {
    const items: SmartInboxVirtualItem[] = [];
    let flatIndex = 0;
    for (const section of sections) {
      const isCollapsed = collapsed[section.key] ?? !section.defaultExpanded;
      const isOpen = !isCollapsed;
      items.push({
        kind: "header",
        key: `section:${section.key}`,
        section,
        isOpen,
        uniqueSenders: isOpen ? [] : collectUniqueSenders(section.emails, 3),
      });
      if (isOpen) {
        for (const email of section.emails) {
          items.push({
            kind: "email",
            key: `${section.key}:${email.id}`,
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

  const resolvedRowHeight =
    estimateRowHeight ?? (isMobile ? 116 : density === "compact" ? 62 : 82);

  const virtualizer = useVirtualizer({
    count: flatItems.length,
    getScrollElement: () =>
      scrollElementRef?.current ??
      scrollParentRef?.current ??
      listRef.current?.parentElement ??
      listRef.current,
    estimateSize: (index) =>
      flatItems[index]?.kind === "header" ? SECTION_HEADER_ESTIMATE_PX : resolvedRowHeight,
    initialRect: { width: 0, height: 600 },
    overscan: 3,
    getItemKey: (index) => flatItems[index]?.key ?? index,
    measureElement: (element, entry, instance) =>
      element.getClientRects().length > 0
        ? measureElement(element, entry, instance)
        : instance.options.estimateSize(Number((element as HTMLElement).dataset.index ?? 0)),
  });
  const rawVirtualItems = virtualizer.getVirtualItems();
  // In jsdom or hidden panes where the scroll container has 0px measured height,
  // virtualizer returns 0 items; fall back to rendering an initial window so focus/a11y/tests work.
  const virtualItems =
    rawVirtualItems.length > 0 || flatItems.length === 0
      ? rawVirtualItems
      : (() => {
          const fallbackCount = Math.min(flatItems.length, JSDOM_FALLBACK_VISIBLE_ITEMS);
          const fallback = [];
          let start = 0;
          for (let i = 0; i < fallbackCount; i++) {
            const size =
              flatItems[i]?.kind === "header" ? SECTION_HEADER_ESTIMATE_PX : resolvedRowHeight;
            fallback.push({
              index: i,
              start,
              end: start + size,
              size,
              lane: 0,
              key: flatItems[i]?.key ?? i,
            });
            start += size;
          }
          return fallback;
        })();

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
        (item.kind === "email" && item.email.id === emailId) ||
        (item.kind === "header" && item.section.key === section.key),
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

  return (
    <div
      ref={listRef}
      data-testid="smart-inbox-list"
      onFocus={trackFocusedRow}
      onBlur={() => { focusedRowRef.current = null; }}
      onPointerDownCapture={() => { usedPointerRef.current = true; }}
      onKeyDownCapture={() => { usedPointerRef.current = false; }}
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

        if (item.kind === "header") {
          const { section, isOpen, uniqueSenders } = item;
          const Icon = section.icon;
          const unreadInSection = section.unreadCount;

          return (
            <div
              key={item.key}
              data-index={virtualRow.index}
              data-smart-section={section.key}
              data-smart-section-header={section.key}
              ref={virtualizer.measureElement}
              style={{
                position: "absolute",
                top: 0,
                left: 0,
                width: "100%",
                transform: `translateY(${virtualRow.start}px)`,
              }}
            >
              <div className="flex items-center gap-2 border-b border-border/60 bg-background/95 px-3 py-1.5 backdrop-blur-sm">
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
                  {unreadInSection > 0 && (
                    <span className="text-[11px] tabular-nums text-muted-foreground">
                      · {unreadInSection} {t("smartInbox.unread", "unread")}
                    </span>
                  )}
                  {!isOpen && uniqueSenders.length > 0 && (
                    <span className="ml-auto flex -space-x-1.5 pr-1">
                      {uniqueSenders.map((sender) => (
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
            </div>
          );
        }

        return (
          <div
            key={item.key}
            data-index={virtualRow.index}
            data-smart-section={item.sectionKey}
            ref={virtualizer.measureElement}
            className="border-b border-border/50"
            style={{
              position: "absolute",
              top: 0,
              left: 0,
              width: "100%",
              transform: `translateY(${virtualRow.start}px)`,
            }}
          >
            {renderRow(item.email, item.flatIndex)}
          </div>
        );
      })}
    </div>
  );
}
