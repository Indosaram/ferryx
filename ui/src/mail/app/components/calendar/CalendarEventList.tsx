import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { observeElementRect, useVirtualizer } from "@tanstack/react-virtual";
import { useTranslation } from "react-i18next";
import { Calendar, MapPin, Plus, RefreshCw } from "lucide-react";
import { Button } from "../ui/Button";
import { Badge } from "../ui/Badge";
import { Skeleton } from "../ui/Skeleton";
import { useToast } from "../ui/Toast";
import { EmptyState } from "../common/EmptyState";
import * as api from "../../api";
import type { AccountSummary, CalendarEvent } from "../../types";
import { mailIntlLocale } from "../ui/utils";
import { parseAllDayDate } from "../../utils/calendarDate";
import { mailErrorMessage } from "../../mail_errors";

interface CalendarEventListProps {
  accountId: string;
  provider?: string;
  accounts?: AccountSummary[];
  onSelectEvent: (event: CalendarEvent) => void;
  onCreateEvent: () => void;
  onReauthorize?: () => void;
}

type DateGroup = "today" | "upcoming" | "past";

const VIRTUALIZE_THRESHOLD = 50;
const eventDayFormatterCache = new Map<string, Intl.DateTimeFormat>();
const eventTimeFormatterCache = new Map<string, Intl.DateTimeFormat>();

function getEventDayFormatter(locale: string): Intl.DateTimeFormat {
  let formatter = eventDayFormatterCache.get(locale);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat(locale, { weekday: "short", month: "short", day: "numeric" });
    eventDayFormatterCache.set(locale, formatter);
  }
  return formatter;
}

function getEventTimeFormatter(locale: string): Intl.DateTimeFormat {
  let formatter = eventTimeFormatterCache.get(locale);
  if (!formatter) {
    formatter = new Intl.DateTimeFormat(locale, { hour: "2-digit", minute: "2-digit" });
    eventTimeFormatterCache.set(locale, formatter);
  }
  return formatter;
}

function getDateGroup(event: CalendarEvent, todayStartMs: number, todayEndMs: number): DateGroup {
  const startMs = event.all_day ? parseAllDayDate(event.dtstart).getTime() : Date.parse(event.dtstart);
  if (startMs >= todayStartMs && startMs < todayEndMs) return "today";
  if (startMs >= todayEndMs) return "upcoming";
  return "past";
}

export function formatEventTime(event: CalendarEvent, group: DateGroup, allDayLabel: string): string {
  const locale = mailIntlLocale();
  const start = event.all_day ? parseAllDayDate(event.dtstart) : new Date(event.dtstart);
  // Today's rows sit under "Today"; every other row needs its date to be readable.
  const day = group === "today" ? "" : getEventDayFormatter(locale).format(start);
  if (event.all_day) return day ? `${day} · ${allDayLabel}` : allDayLabel;
  const timeFmt = getEventTimeFormatter(locale);
  const time = timeFmt.format(start);
  const range = event.dtend
    ? `${time} – ${timeFmt.format(new Date(event.dtend))}`
    : time;
  return day ? `${day} · ${range}` : range;
}

type FlatCalendarRow =
  | { type: "header"; group: DateGroup; key: string }
  | { type: "event"; group: DateGroup; event: CalendarEvent; key: string };

function rsvpVariant(status: string | null): "default" | "secondary" | "destructive" | "success" {
  switch (status) {
    case "accepted": return "success";
    case "declined": return "destructive";
    case "tentative": return "secondary";
    default: return "secondary";
  }
}

function EventListSkeleton() {
  return (
    <div className="flex flex-col gap-1 p-2">
      {Array.from({ length: 5 }).map((_, i) => (
        <div key={i} className="flex items-center gap-3 rounded-lg px-3 py-3">
          <Skeleton className="h-8 w-8 shrink-0 rounded-lg" />
          <div className="flex-1 space-y-2">
            <Skeleton className="h-3.5 w-40" />
            <Skeleton className="h-3 w-24" />
          </div>
          <Skeleton className="h-5 w-16 rounded-full" />
        </div>
      ))}
    </div>
  );
}

export function CalendarEventList({ accountId, provider, accounts, onSelectEvent, onCreateEvent, onReauthorize }: CalendarEventListProps) {
  const { t } = useTranslation();
  const { toast } = useToast();
  const [events, setEvents] = useState<CalendarEvent[]>([]);
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [syncing, setSyncing] = useState(false);
  const [reauthRequired, setReauthRequired] = useState(false);

  const gmailAccounts = useMemo(
    () => (accounts ?? []).filter((a) => a.auth_type === "oauth2_gmail" || a.provider === "gmail"),
    [accounts],
  );

  const effectiveAccountId = accountId || gmailAccounts[0]?.id || "";
  const isGmail =
    provider === "gmail" ||
    !!gmailAccounts.find((a) => a.id === effectiveAccountId);

  const fetchEvents = useCallback(async () => {
    if (!effectiveAccountId) {
      setEvents([]);
      setLoadError(null);
      setLoading(false);
      return;
    }
    try {
      setLoading(true);
      const result = await api.listCalendarEvents(effectiveAccountId);
      const sorted = result
        .map((event, index) => {
          const ts = Date.parse(event.dtstart);
          return { event, ts: Number.isNaN(ts) ? 0 : ts, index };
        })
        .sort((a, b) => (a.ts - b.ts) || (a.index - b.index))
        .map((entry) => entry.event);
      setEvents(sorted);
      setLoadError(null);
    } catch (err) {
      setLoadError(mailErrorMessage(err, t("common.error")));
    } finally {
      setLoading(false);
    }
  }, [effectiveAccountId, t]);

  useEffect(() => {
    fetchEvents();
  }, [fetchEvents]);

  useEffect(() => {
    const handler = (e: Event) => {
      const detail = (e as CustomEvent).detail;
      if (typeof detail === "string" && detail !== effectiveAccountId) return;
      void fetchEvents();
    };
    window.addEventListener("calendar-events-changed", handler);
    return () => window.removeEventListener("calendar-events-changed", handler);
  }, [effectiveAccountId, fetchEvents]);

  const handleRefresh = useCallback(async () => {
    const targets = gmailAccounts.length > 0
      ? gmailAccounts.map((a) => a.id)
      : (isGmail && effectiveAccountId ? [effectiveAccountId] : []);
    if (targets.length === 0) {
      await fetchEvents();
      return;
    }
    setSyncing(true);
    try {
      let total = 0;
      let needsReauth = false;
      for (const id of targets) {
        try {
          const result = await api.syncGoogleCalendar(id);
          if (result.reauthorize_required) needsReauth = true;
          else total += result.events_upserted + result.events_deleted;
        } catch (err) {
          const message = err instanceof Error ? err.message : String(err);
          toast("error", t("calendar.refreshError", { error: message }));
        }
      }
      if (needsReauth) {
        setReauthRequired(true);
        toast("warning", t("calendar.reauthorizeRequired"));
      } else {
        setReauthRequired(false);
        if (total > 0) toast("success", t("calendar.refreshSuccess", { count: total }));
        await fetchEvents();
      }
    } finally {
      setSyncing(false);
    }
  }, [gmailAccounts, isGmail, effectiveAccountId, fetchEvents, t, toast]);

  const renderHeader = (showCreate: boolean) => (
    <div className="flex items-center justify-between border-b border-border px-4 py-3">
      <h2 className="text-sm font-semibold text-foreground">{t("calendar.title")}</h2>
      <div className="flex items-center gap-1">
        <Button variant="ghost" size="sm" onClick={() => void handleRefresh()} disabled={syncing} aria-label={t("calendar.refresh")} title={t("calendar.refresh")}>
          <RefreshCw size={16} className={syncing ? "animate-spin" : ""} />
        </Button>
        {showCreate && (
          <Button variant="ghost" size="sm" onClick={onCreateEvent}>
            <Plus size={16} />
            {t("calendar.createEvent")}
          </Button>
        )}
      </div>
    </div>
  );

  const reauthBanner = reauthRequired ? (
    <div className="border-b border-border bg-status-warning-container px-4 py-3">
      <div className="flex items-center justify-between gap-3">
        <p className="text-xs text-status-warning-on dark:text-status-warning-on">
          {t("calendar.reauthorizeRequired")}
        </p>
        {onReauthorize && (
          <Button variant="secondary" size="sm" onClick={onReauthorize}>
            {t("calendar.reauthorizeAction")}
          </Button>
        )}
      </div>
    </div>
  ) : null;

  const scrollContainerRef = useRef<HTMLDivElement>(null);

  const { grouped, flatRows } = useMemo(() => {
    const groups: Record<DateGroup, CalendarEvent[]> = { today: [], upcoming: [], past: [] };
    const now = new Date();
    const todayStartMs = new Date(now.getFullYear(), now.getMonth(), now.getDate()).getTime();
    const todayEndMs = todayStartMs + 86400000;
    for (const event of events) {
      groups[getDateGroup(event, todayStartMs, todayEndMs)].push(event);
    }
    const order: DateGroup[] = ["today", "upcoming", "past"];
    const rows: FlatCalendarRow[] = [];
    for (const group of order) {
      const items = groups[group];
      if (items.length === 0) continue;
      rows.push({ type: "header", group, key: `header-${group}` });
      for (const event of items) {
        rows.push({ type: "event", group, event, key: event.id });
      }
    }
    return { grouped: groups, flatRows: rows };
  }, [events]);

  const shouldVirtualize = !loading && events.length > VIRTUALIZE_THRESHOLD;
  const rowVirtualizer = useVirtualizer({
    count: shouldVirtualize ? flatRows.length : 0,
    getScrollElement: () => scrollContainerRef.current,
    estimateSize: (index) => (flatRows[index]?.type === "header" ? 32 : 64),
    overscan: 6,
    initialRect: { width: 400, height: 600 },
    observeElementRect: (instance, cb) =>
      observeElementRect(instance, (rect) => {
        if (rect.height > 0 || rect.width > 0) {
          cb(rect);
        }
      }),
  });

  if (loading) {
    return (
      <div className="flex h-full flex-col">
        {renderHeader(false)}
        {reauthBanner}
        <EventListSkeleton />
      </div>
    );
  }

  if (loadError && events.length === 0) {
    return (
      <div className="flex h-full flex-col">
        {renderHeader(false)}
        {reauthBanner}
        <div className="flex flex-1 items-center justify-center p-8" role="alert">
          <EmptyState
            title={t("calendar.loadErrorTitle")}
            description={loadError}
            icon={<Calendar size={28} className="text-muted-foreground" />}
            action={{ label: t("common.retry"), onClick: () => void fetchEvents() }}
          />
        </div>
      </div>
    );
  }

  if (events.length === 0) {
    return (
      <div className="flex h-full flex-col">
        {renderHeader(true)}
        {reauthBanner}
        <div className="flex flex-1 items-center justify-center p-8">
          <EmptyState
            title={t("calendar.emptyTitle")}
            description={t("calendar.emptyDescription")}
            icon={<Calendar size={28} className="text-muted-foreground" />}
            action={{ label: t("calendar.createEvent"), onClick: onCreateEvent }}
          />
        </div>
      </div>
    );
  }

  const allDayLabel = t("calendar.allDay");
  const groupOrder: DateGroup[] = ["today", "upcoming", "past"];

  const renderEventButton = (event: CalendarEvent, group: DateGroup) => (
    <button
      key={event.id}
      type="button"
      onClick={() => onSelectEvent(event)}
      className="flex w-full items-center gap-3 rounded-lg px-3 py-3 text-left transition-colors hover:bg-surface-hover focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-primary"
    >
      <div className="flex h-8 w-8 shrink-0 items-center justify-center rounded-lg bg-primary/10">
        <Calendar size={16} className="text-primary" />
      </div>
      <div className="min-w-0 flex-1">
        <p className="truncate text-sm font-medium text-foreground">{event.summary}</p>
        <p className="text-xs text-muted-foreground">
          {formatEventTime(event, group, allDayLabel)}
        </p>
      </div>
      <div className="flex min-w-0 shrink-0 items-center gap-2">
        {event.location && (
          <div className="flex min-w-0 items-center gap-1 text-xs text-muted-foreground">
            <MapPin size={12} className="shrink-0" aria-hidden="true" />
            <span className="max-w-[8rem] truncate" title={event.location}>{event.location}</span>
          </div>
        )}
        {event.rsvp_status && (
          <Badge variant={rsvpVariant(event.rsvp_status)}>
            {t(`calendar.rsvp.${event.rsvp_status}`)}
          </Badge>
        )}
      </div>
    </button>
  );

  return (
    <div className="flex h-full flex-col">
      {renderHeader(true)}
      {reauthBanner}
      <div ref={scrollContainerRef} className="flex-1 overflow-y-auto">
        {shouldVirtualize ? (
          <div
            style={{
              height: `${rowVirtualizer.getTotalSize()}px`,
              width: "100%",
              position: "relative",
            }}
          >
            {rowVirtualizer.getVirtualItems().map((virtualRow) => {
              const row = flatRows[virtualRow.index];
              if (!row) return null;
              return (
                <div
                  key={row.key}
                  style={{
                    position: "absolute",
                    top: 0,
                    left: 0,
                    width: "100%",
                    transform: `translateY(${virtualRow.start}px)`,
                  }}
                >
                  {row.type === "header" ? (
                    <div className="bg-background px-4 py-2">
                      <span className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                        {t(`calendar.group.${row.group}`)}
                      </span>
                    </div>
                  ) : (
                    <div className="px-2">
                      {renderEventButton(row.event, row.group)}
                    </div>
                  )}
                </div>
              );
            })}
          </div>
        ) : (
          groupOrder.map((group) => {
            const items = grouped[group];
            if (items.length === 0) return null;
            return (
              <div key={group}>
                <div className="sticky top-0 z-10 bg-background px-4 py-2">
                  <span className="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
                    {t(`calendar.group.${group}`)}
                  </span>
                </div>
                <div className="flex flex-col gap-0.5 px-2">
                  {items.map((event) => renderEventButton(event, group))}
                </div>
              </div>
            );
          })
        )}
      </div>
    </div>
  );
}
