import { useLayoutEffect, useMemo, useRef, useState, type FocusEvent, type ReactNode } from "react";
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
}

export interface SmartInboxListProps {
  emails: EmailSummary[];
  pinnedIds?: Set<string>;
  renderRow: (email: EmailSummary, index: number) => ReactNode;
  onArchiveSection?: (sectionKey: SmartSectionKey, emailIds: string[]) => void;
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
}: SmartInboxListProps) {
  const { t } = useTranslation();
  const [collapsed, setCollapsed] = useState<Partial<Record<SmartSectionKey, boolean>>>({
    newsletter: true,
    promotion: true,
  });

  const sections = useMemo<SmartSectionGroup[]>(() => {
    const grouped = groupSmartInboxEmails(emails, pinnedIds);
    const ordered: SmartSectionGroup[] = [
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
    return ordered.filter((section) => section.emails.length > 0);
  }, [emails, pinnedIds, t]);

  // Pinning moves a mail to another section, which mounts a new row for it: when the old row held
  // focus, hand it to the new row, or to the section's header while that section is collapsed.
  const listRef = useRef<HTMLDivElement>(null);
  const focusedRowRef = useRef<HTMLElement | null>(null);
  // The row's context menu reports here as well: React events pass through its portal.
  const usedPointerRef = useRef(false);
  const trackFocusedRow = (event: FocusEvent<HTMLDivElement>) => {
    focusedRowRef.current = event.target.closest<HTMLElement>("[data-email-row-id]");
  };
  useLayoutEffect(() => {
    const focusedRow = focusedRowRef.current;
    if (!focusedRow || focusedRow.isConnected) return;
    focusedRowRef.current = null;
    if (document.activeElement !== document.body) return;
    const emailId = focusedRow.dataset.emailRowId;
    const section = sections.find((candidate) => candidate.emails.some((email) => email.id === emailId));
    if (!section) return;
    const rows = listRef.current?.querySelectorAll<HTMLElement>("[data-email-row-id]") ?? [];
    const next =
      Array.from(rows).find((row) => row.dataset.emailRowId === emailId) ??
      listRef.current?.querySelector<HTMLElement>(`[data-smart-section="${section.key}"] button`);
    // A click must not scroll the list away from the pointer; the keyboard needs to see its focus.
    next?.focus({ preventScroll: usedPointerRef.current });
  }, [sections]);

  const toggleSection = (key: SmartSectionKey, currentOpen: boolean) => {
    setCollapsed((prev) => ({ ...prev, [key]: currentOpen }));
  };

  let flatIndex = 0;

  return (
    <div
      ref={listRef}
      data-testid="smart-inbox-list"
      className="divide-y divide-border"
      onFocus={trackFocusedRow}
      onBlur={() => { focusedRowRef.current = null; }}
      onPointerDownCapture={() => { usedPointerRef.current = true; }}
      onKeyDownCapture={() => { usedPointerRef.current = false; }}
    >
      {sections.map((section) => {
        const isCollapsed = collapsed[section.key] ?? !section.defaultExpanded;
        const isOpen = !isCollapsed;
        const Icon = section.icon;
        const unreadInSection = section.emails.filter((e) => !e.is_read).length;
        const uniqueSenders = section.emails
          .filter(
            (e, idx, arr) =>
              arr.findIndex((other) => other.from_address === e.from_address) === idx,
          )
          .slice(0, 3);

        return (
          <section key={section.key} data-smart-section={section.key}>
            <div className="sticky top-0 z-10 flex items-center gap-2 border-b border-border/60 bg-background/95 px-3 py-1.5 backdrop-blur-sm">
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
            {isOpen && (
              <div className="divide-y divide-border/50">
                {section.emails.map((email) => {
                  const idx = flatIndex++;
                  return <div key={email.id}>{renderRow(email, idx)}</div>;
                })}
              </div>
            )}
          </section>
        );
      })}
    </div>
  );
}
