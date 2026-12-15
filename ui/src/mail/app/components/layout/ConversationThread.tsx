import { useEffect, useMemo, useRef, useState } from "react";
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

/** Message time in the mail language; the year is shown for messages not from the current year. */
export function formatMessageTime(date: string, now: Date = new Date()): string {
  const d = new Date(date);
  if (Number.isNaN(d.getTime())) return "";
  return d.toLocaleString(mailIntlLocale(), {
    ...(d.getFullYear() === now.getFullYear() ? {} : { year: "numeric" }),
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  });
}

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
  useEffect(() => {
    const next = new Set<string>();
    for (const m of ordered) {
      if (m.id === selectedEmailId || m.id === latestId || !m.is_read) {
        next.add(m.id);
      }
    }
    if (next.size === 0 && latestId) next.add(latestId);
    setExpanded(next);
  }, [ordered, selectedEmailId, latestId]);

  const [details, setDetails] = useState<Record<string, EmailDetail>>({});
  // A message whose detail failed to load shows the reason and a retry in place, instead of
  // a loading line that never ends.
  const [loadErrors, setLoadErrors] = useState<Record<string, string>>({});
  const inFlight = useRef<Set<string>>(new Set());
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useEffect(() => {
    const id = selectedDetail?.email?.id;
    if (!id) return;
    setDetails((prev) => (prev[id] ? prev : { ...prev, [id]: selectedDetail }));
  }, [selectedDetail]);

  useEffect(() => {
    for (const id of expanded) {
      if (details[id] || loadErrors[id] || inFlight.current.has(id)) continue;
      inFlight.current.add(id);
      api
        .getEmail(id)
        .then((detail) => {
          if (mountedRef.current) setDetails((prev) => ({ ...prev, [id]: detail }));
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
  }, [expanded, details, loadErrors, t]);

  const retryLoad = (id: string) =>
    setLoadErrors((prev) => {
      const next = { ...prev };
      delete next[id];
      return next;
    });

  const actionClassName = cn(
    "mail-pressable inline-flex items-center gap-1.5 rounded-md text-xs font-medium text-muted-foreground transition-colors hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
    isMobile ? "h-11 min-w-11 px-3" : "h-7 px-2.5 pointer-coarse:h-11 pointer-coarse:min-w-11",
  );

  const toggle = (id: string) =>
    setExpanded((prev) => {
      const n = new Set(prev);
      if (n.has(id)) n.delete(id);
      else n.add(id);
      return n;
    });

  return (
    <ul className="flex flex-col gap-2 px-4 py-4" aria-label={t("email.thread.conversation")}>
      {ordered.map((m) => {
        const isExpanded = expanded.has(m.id);
        const detail = details[m.id];
        const isSelected = m.id === selectedEmailId;
        return (
          <li
            key={m.id}
            className={`overflow-hidden rounded-xl border transition-colors ${
              isSelected ? "border-border bg-primary/[0.06]" : "border-border/70 bg-card/40"
            }`}
          >
            <button
              type="button"
              onClick={() => toggle(m.id)}
              aria-expanded={isExpanded}
              aria-label={`${m.from_name || m.from_address}, ${formatMessageTime(m.date)}`}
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
              <span className="shrink-0 text-xs tabular-nums text-muted-foreground">{formatMessageTime(m.date)}</span>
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
                ) : loadErrors[m.id] ? (
                  <div role="alert" className="flex flex-wrap items-center gap-3 px-6 py-6 text-sm">
                    <span className="min-w-0 flex-1 text-destructive">{loadErrors[m.id]}</span>
                    <button
                      type="button"
                      onClick={() => retryLoad(m.id)}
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
      })}
    </ul>
  );
}
