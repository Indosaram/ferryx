import { memo, useCallback, useEffect, useMemo, useRef, useState } from "react";
import { ChevronDown, Forward, Paperclip, Reply, Star } from "lucide-react";

import type { EmailDetail, EmailSummary } from "../../types";
import * as api from "../../api";
import { useTranslation } from "react-i18next";
import { Avatar } from "../ui/Avatar";
import { Skeleton } from "../ui/Skeleton";
import { mailIntlLocale } from "../ui/utils";
import { mailErrorMessage } from "../../mail_errors";
import { cn } from "../../lib/utils";
import { useIsMobile } from "../../utils/platform";
import { EmailBodyView } from "./EmailBodyView";

interface ConversationThreadProps {
  threadEmails: EmailSummary[];
  selectedEmailId: string;
  selectedDetail: EmailDetail | null;
  pgpDecryptedText?: string | null;
  smimeDecryptedText?: string | null;
  translatedText?: string | null;
  translatedHtml?: string | null;
  showOriginalBody?: boolean;
  onToggleShowOriginal?: () => void;
  onEmailAddressClick?: (email: string) => void;
  onReply?: (emailId: string) => void;
  onForward?: (emailId: string) => void;
  onToggleStar?: (emailId: string) => void;
}

/** Maximum number of unread messages automatically expanded on thread open. */
export const MAX_AUTO_EXPAND_UNREAD = 5;

const messageTimeFormatters = new Map<
  string,
  { sameYear: Intl.DateTimeFormat; otherYear: Intl.DateTimeFormat }
>();

function getMessageTimeFormatters(locale: string) {
  let entry = messageTimeFormatters.get(locale);
  if (!entry) {
    entry = {
      sameYear: new Intl.DateTimeFormat(locale, {
        month: "short",
        day: "numeric",
        hour: "numeric",
        minute: "2-digit",
      }),
      otherYear: new Intl.DateTimeFormat(locale, {
        year: "numeric",
        month: "short",
        day: "numeric",
        hour: "numeric",
        minute: "2-digit",
      }),
    };
    messageTimeFormatters.set(locale, entry);
  }
  return entry;
}

/** Message time in the mail language; the year is shown for messages not from the current year. */
export function formatMessageTime(date: string, now: Date = new Date()): string {
  const d = new Date(date);
  if (Number.isNaN(d.getTime())) return "";
  const formatters = getMessageTimeFormatters(mailIntlLocale());
  return d.getFullYear() === now.getFullYear()
    ? formatters.sameYear.format(d)
    : formatters.otherYear.format(d);
}

interface ThreadMessageItemProps {
  message: EmailSummary;
  isExpanded: boolean;
  isSelected: boolean;
  detail: EmailDetail | undefined;
  loadError: string | undefined;
  formattedTime: string;
  actionClassName: string;
  isMobile: boolean;
  pgpDecryptedText?: string | null;
  smimeDecryptedText?: string | null;
  translatedText?: string | null;
  translatedHtml?: string | null;
  showOriginalBody?: boolean;
  onToggleShowOriginal?: () => void;
  onEmailAddressClick?: (email: string) => void;
  onReply?: (emailId: string) => void;
  onForward?: (emailId: string) => void;
  onToggleStar?: (emailId: string) => void;
  onToggle: (id: string) => void;
  onRetry: (id: string) => void;
}

const ThreadMessageItem = memo(function ThreadMessageItem({
  message: m,
  isExpanded,
  isSelected,
  detail,
  loadError,
  formattedTime,
  actionClassName,
  isMobile,
  pgpDecryptedText,
  smimeDecryptedText,
  translatedText,
  translatedHtml,
  showOriginalBody,
  onToggleShowOriginal,
  onEmailAddressClick,
  onReply,
  onForward,
  onToggleStar,
  onToggle,
  onRetry,
}: ThreadMessageItemProps) {
  const { t } = useTranslation();

  return (
    <li
      className={`overflow-hidden rounded-xl border transition-colors ${
        isSelected ? "border-border bg-primary/[0.06]" : "border-border/70 bg-card/40"
      }`}
    >
      <button
        type="button"
        onClick={() => onToggle(m.id)}
        aria-expanded={isExpanded}
        aria-label={`${m.from_name || m.from_address}, ${formattedTime}`}
        className="flex min-h-14 w-full items-center gap-3 px-4 py-3 text-left transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-inset focus-visible:ring-ring"
      >
        <Avatar
          name={m.from_name || m.from_address}
          email={m.from_address}
          size="sm"
          className="shrink-0"
        />
        <span className="flex min-w-0 flex-1 flex-col">
          <span
            className={`truncate text-sm ${
              m.is_read ? "font-normal text-foreground" : "font-semibold text-foreground"
            }`}
          >
            {m.from_name || m.from_address}
          </span>
          {!isExpanded && (
            <span className="truncate text-xs text-muted-foreground">{m.snippet}</span>
          )}
        </span>
        {m.has_attachments && (
          <Paperclip className="h-3.5 w-3.5 shrink-0 text-muted-foreground" aria-hidden="true" />
        )}
        {m.is_starred && (
          <Star className="h-3.5 w-3.5 shrink-0 fill-amber-400 text-amber-400" aria-hidden="true" />
        )}
        <span className="shrink-0 text-xs tabular-nums text-muted-foreground">{formattedTime}</span>
        <ChevronDown
          className={`mail-disclosure h-4 w-4 shrink-0 text-muted-foreground ${
            isExpanded ? "rotate-180" : ""
          }`}
          aria-hidden="true"
        />
      </button>

      {isExpanded && (
        <div className="border-t border-border/60 animate-fade-in">
          {detail ? (
            <>
              <EmailBodyView
                emailDetail={detail}
                onEmailAddressClick={onEmailAddressClick}
                {...(isSelected
                  ? {
                      pgpDecryptedText,
                      smimeDecryptedText,
                      translatedText,
                      translatedHtml,
                      showOriginalBody,
                      onToggleShowOriginal,
                    }
                  : {})}
              />
              {(onReply || onForward || onToggleStar) && (
                <div className="flex items-center gap-1.5 border-t border-border/50 px-4 py-2">
                  {onReply && (
                    <button
                      type="button"
                      onClick={() => onReply(m.id)}
                      className={actionClassName}
                    >
                      <Reply size={isMobile ? 16 : 13} />
                      <span>{t("email.reply")}</span>
                    </button>
                  )}
                  {onForward && (
                    <button
                      type="button"
                      onClick={() => onForward(m.id)}
                      className={actionClassName}
                    >
                      <Forward size={isMobile ? 16 : 13} />
                      <span>{t("email.actions.forward")}</span>
                    </button>
                  )}
                  {onToggleStar && (
                    <button
                      type="button"
                      onClick={() => onToggleStar(m.id)}
                      aria-label={m.is_starred ? t("email.row.unstar") : t("email.row.star")}
                      title={m.is_starred ? t("email.row.unstar") : t("email.row.star")}
                      className={cn(actionClassName, "ml-auto justify-center")}
                    >
                      <Star
                        size={isMobile ? 16 : 13}
                        className={m.is_starred ? "fill-amber-400 text-amber-400" : undefined}
                      />
                    </button>
                  )}
                </div>
              )}
            </>
          ) : loadError ? (
            <div role="alert" className="flex flex-wrap items-center gap-3 px-6 py-6 text-sm">
              <span className="min-w-0 flex-1 text-destructive">{loadError}</span>
              <button
                type="button"
                onClick={() => onRetry(m.id)}
                className={cn(actionClassName, "border border-border text-foreground")}
              >
                {t("common.retry")}
              </button>
            </div>
          ) : (
            <div role="status" aria-label={t("email.thread.loadingMessage")} className="space-y-3 px-6 py-6">
              <Skeleton className="h-4 w-full" />
              <Skeleton className="h-4 w-5/6" />
              <Skeleton className="h-4 w-2/3" />
            </div>
          )}
        </div>
      )}
    </li>
  );
});

// Regression contract: a conversation MUST be ordered by message date. The
// backend returns thread messages grouped by sender (non-chronological); render
// order is established by the date sort below, never by backend order.
export function ConversationThread({
  threadEmails,
  selectedEmailId,
  selectedDetail,
  pgpDecryptedText,
  smimeDecryptedText,
  translatedText,
  translatedHtml,
  showOriginalBody,
  onToggleShowOriginal,
  onEmailAddressClick,
  onReply,
  onForward,
  onToggleStar,
}: ConversationThreadProps) {
  const { t } = useTranslation();
  const isMobile = useIsMobile();

  const ordered = useMemo(
    () =>
      [...threadEmails].sort(
        (a, b) => new Date(a.date).getTime() - new Date(b.date).getTime(),
      ),
    [threadEmails],
  );
  const latestId = ordered.length ? ordered[ordered.length - 1].id : null;

  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [collapsedUnreadCount, setCollapsedUnreadCount] = useState(0);

  useEffect(() => {
    const next = new Set<string>();
    if (selectedEmailId) next.add(selectedEmailId);
    if (latestId) next.add(latestId);

    // Cap auto-expanded unread messages to the most recent MAX_AUTO_EXPAND_UNREAD
    // so huge unread threads (e.g. 200 messages) never freeze the main thread.
    let unreadAdded = 0;
    let unreadSkipped = 0;
    for (let i = ordered.length - 1; i >= 0; i -= 1) {
      const m = ordered[i];
      if (!m.is_read && !next.has(m.id)) {
        if (unreadAdded < MAX_AUTO_EXPAND_UNREAD) {
          next.add(m.id);
          unreadAdded += 1;
        } else {
          unreadSkipped += 1;
        }
      }
    }
    if (next.size === 0 && latestId) next.add(latestId);
    setExpanded(next);
    setCollapsedUnreadCount(unreadSkipped);
  }, [ordered, selectedEmailId, latestId]);

  const [details, setDetails] = useState<Record<string, EmailDetail>>({});
  // A message whose detail failed to load shows the reason and a retry in place, instead of
  // a loading line that never ends.
  const [loadErrors, setLoadErrors] = useState<Record<string, string>>({});
  const inFlight = useRef<Set<string>>(new Set());
  const pendingDetailsRef = useRef<Record<string, EmailDetail>>({});
  const flushTimerRef = useRef<number | null>(null);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (flushTimerRef.current !== null) {
        if (typeof cancelAnimationFrame === "function") {
          cancelAnimationFrame(flushTimerRef.current);
        } else {
          window.clearTimeout(flushTimerRef.current);
        }
        flushTimerRef.current = null;
      }
    };
  }, []);

  const scheduleDetailsFlush = useCallback(() => {
    if (flushTimerRef.current !== null) return;
    const flush = () => {
      flushTimerRef.current = null;
      if (!mountedRef.current) return;
      const batch = pendingDetailsRef.current;
      const keys = Object.keys(batch);
      if (keys.length === 0) return;
      pendingDetailsRef.current = {};
      setDetails((prev) => ({ ...prev, ...batch }));
    };
    if (typeof requestAnimationFrame === "function") {
      flushTimerRef.current = requestAnimationFrame(flush);
    } else {
      flushTimerRef.current = window.setTimeout(flush, 16);
    }
  }, []);

  useEffect(() => {
    const id = selectedDetail?.email?.id;
    if (!id) return;
    setDetails((prev) => (prev[id] ? prev : { ...prev, [id]: selectedDetail }));
  }, [selectedDetail]);

  useEffect(() => {
    for (const id of expanded) {
      if (details[id] || pendingDetailsRef.current[id] || loadErrors[id] || inFlight.current.has(id)) {
        continue;
      }
      inFlight.current.add(id);
      api
        .getEmail(id)
        .then((detail) => {
          if (!mountedRef.current) return;
          pendingDetailsRef.current[id] = detail;
          scheduleDetailsFlush();
        })
        .catch((err: unknown) => {
          if (mountedRef.current) {
            setLoadErrors((prev) => ({ ...prev, [id]: mailErrorMessage(err, t("email.thread.loadFailed")) }));
          }
        })
        .finally(() => {
          inFlight.current.delete(id);
        });
    }
  }, [expanded, details, loadErrors, scheduleDetailsFlush, t]);

  const retryLoad = useCallback(
    (id: string) =>
      setLoadErrors((prev) => {
        const next = { ...prev };
        delete next[id];
        return next;
      }),
    [],
  );

  const actionClassName = useMemo(
    () =>
      cn(
        "mail-pressable inline-flex items-center gap-1.5 rounded-md text-xs font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
        isMobile ? "h-11 min-w-11 px-3" : "h-7 px-2.5 pointer-coarse:h-11 pointer-coarse:min-w-11",
      ),
    [isMobile],
  );

  const toggle = useCallback(
    (id: string) =>
      setExpanded((prev) => {
        const n = new Set(prev);
        if (n.has(id)) n.delete(id);
        else n.add(id);
        return n;
      }),
    [],
  );

  const expandAllUnread = useCallback(() => {
    setExpanded((prev) => {
      const next = new Set(prev);
      for (const m of ordered) {
        if (!m.is_read) next.add(m.id);
      }
      return next;
    });
    setCollapsedUnreadCount(0);
  }, [ordered]);

  return (
    <ul className="flex flex-col gap-2 px-4 py-4" aria-label={t("email.thread.conversation")}>
      {collapsedUnreadCount > 0 && (
        <li>
          <button
            type="button"
            onClick={expandAllUnread}
            className="w-full rounded-lg border border-dashed border-border bg-card/40 px-4 py-2 text-center text-xs font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            {t("email.thread.expandAllUnread", {
              count: collapsedUnreadCount,
              defaultValue: `Expand ${collapsedUnreadCount} older unread messages`,
            })}
          </button>
        </li>
      )}
      {ordered.map((m) => (
        <ThreadMessageItem
          key={m.id}
          message={m}
          isExpanded={expanded.has(m.id)}
          isSelected={m.id === selectedEmailId}
          detail={details[m.id]}
          loadError={loadErrors[m.id]}
          formattedTime={formatMessageTime(m.date)}
          actionClassName={actionClassName}
          isMobile={isMobile}
          pgpDecryptedText={m.id === selectedEmailId ? pgpDecryptedText : undefined}
          smimeDecryptedText={m.id === selectedEmailId ? smimeDecryptedText : undefined}
          translatedText={m.id === selectedEmailId ? translatedText : undefined}
          translatedHtml={m.id === selectedEmailId ? translatedHtml : undefined}
          showOriginalBody={m.id === selectedEmailId ? showOriginalBody : undefined}
          onToggleShowOriginal={m.id === selectedEmailId ? onToggleShowOriginal : undefined}
          onEmailAddressClick={onEmailAddressClick}
          onReply={onReply}
          onForward={onForward}
          onToggleStar={onToggleStar}
          onToggle={toggle}
          onRetry={retryLoad}
        />
      ))}
    </ul>
  );
}
