import { createContext, memo, useContext, useMemo, useState, useCallback, useEffect, useRef } from "react";
import { getMailItem, MAIL_CALENDAR_WEEK_START_STORAGE_KEY } from "@/lib/storageKeys";
import { Calendar, dateFnsLocalizer, type Event as RbcEvent } from "react-big-calendar";
import { useMailPaneWidth } from "../../pane_width";
import { cn } from "../../lib/utils";
import dragAndDropModule from "react-big-calendar/lib/addons/dragAndDrop";
import { format, parse, startOfWeek, endOfWeek, getDay, addMonths, subMonths, addWeeks, subWeeks, addDays, subDays } from "date-fns";
import { enUS, ko } from "date-fns/locale";
import { useTranslation } from "react-i18next";
import i18next from "i18next";
import { resolveDragAndDrop } from "./dragAndDropImport";
import { RefreshCw, Search, ChevronLeft, ChevronRight, X, Calendar as CalendarIcon, Printer, Lock, Repeat, Video, MapPin, Copy, Download, Globe, Trash2 } from "lucide-react";
import { Button } from "../ui/Button";
import { errorToastMessage, useToast, type StructuredMessage } from "../ui/Toast";
import { tr } from "../../i18n/language";
import * as api from "../../api";
import type { AccountSummary, CalendarEvent } from "../../types";
import { toZonedTime } from "date-fns-tz";
import { isCalendarReadOnly, isEventReadOnly } from "./eventReadOnly";
import { mailIntlLocale } from "../ui/utils";
import { parseAllDayDate } from "../../utils/calendarDate";
import { MiniCalendar } from "./MiniCalendar";
import { YearView } from "./YearView";
import { useCalendarClient } from "../../hooks/useCalendarClient";
import { openExternalUrl } from "../../utils/openExternal";
import { TodayPanel } from "./TodayPanel";
import { MobileDayView } from "./MobileDayView";
import { Tooltip, TooltipTrigger, TooltipContent, TooltipProvider } from "../ui/Tooltip";
import {
  ContextMenu,
  ContextMenuTrigger,
  ContextMenuContent,
  ContextMenuItem,
  ContextMenuSeparator,
  ContextMenuShortcut,
  ContextMenuSub,
  ContextMenuSubContent,
  ContextMenuSubTrigger,
  ContextMenuRadioGroup,
  ContextMenuRadioItem,
} from "../ui/context-menu";
import "react-big-calendar/lib/css/react-big-calendar.css";
import "react-big-calendar/lib/addons/dragAndDrop/styles.css";
import "./calendar-grid.css";

const locales = { "en-US": enUS, ko };
const LOCAL_TIME_ZONE = Intl.DateTimeFormat().resolvedOptions().timeZone;

interface AttendeeSummary {
  accepted: number;
  declined: number;
  pending: number;
}

const attendeeSummaryCache = new WeakMap<CalendarEvent, AttendeeSummary | null>();

const getAttendeeSummary = (event: CalendarEvent): AttendeeSummary | null => {
  if (attendeeSummaryCache.has(event)) {
    return attendeeSummaryCache.get(event) ?? null;
  }
  const attendeesJson = event.attendees_json;
  if (!attendeesJson) {
    attendeeSummaryCache.set(event, null);
    return null;
  }
  try {
    const list = JSON.parse(attendeesJson);
    if (!Array.isArray(list) || list.length === 0) {
      attendeeSummaryCache.set(event, null);
      return null;
    }
    let accepted = 0;
    let declined = 0;
    let pending = 0;
    list.forEach((att: any) => {
      const status = att.responseStatus || att.response_status || "";
      if (status === "accepted") accepted++;
      else if (status === "declined") declined++;
      else pending++;
    });
    const summary = accepted === 0 && declined === 0 && pending === 0 ? null : { accepted, declined, pending };
    attendeeSummaryCache.set(event, summary);
    return summary;
  } catch {
    attendeeSummaryCache.set(event, null);
    return null;
  }
};

const eventRangeFormatters = new Map<
  string,
  { day: Intl.DateTimeFormat; time: Intl.DateTimeFormat }
>();

function getEventRangeFormatters(locale: string, timeZone: string) {
  const key = `${locale}|${timeZone}`;
  let entry = eventRangeFormatters.get(key);
  if (!entry) {
    entry = {
      day: new Intl.DateTimeFormat(locale, { timeZone, weekday: "short", month: "short", day: "numeric" }),
      time: new Intl.DateTimeFormat(locale, { timeZone, hour: "2-digit", minute: "2-digit" }),
    };
    eventRangeFormatters.set(key, entry);
  }
  return entry;
}

const allDayFormatters = new Map<string, Intl.DateTimeFormat>();

function getAllDayFormatter(locale: string) {
  let fmt = allDayFormatters.get(locale);
  if (!fmt) {
    fmt = new Intl.DateTimeFormat(locale, { weekday: "short", month: "short", day: "numeric" });
    allDayFormatters.set(locale, fmt);
  }
  return fmt;
}

const getGoogleCalendarUrl = (externalId: string, calendarId: string) => {
  try {
    const raw = `${externalId} ${calendarId}`;
    const encoded = btoa(raw).replace(/=/g, "");
    return `https://calendar.google.com/calendar/event?eid=${encoded}`;
  } catch (e) {
    return `https://calendar.google.com/calendar/r/event`;
  }
};

const localizer = dateFnsLocalizer({
  format,
  parse,
  startOfWeek: (date: Date) => {
    const ws = getMailItem(MAIL_CALENDAR_WEEK_START_STORAGE_KEY) || "0";
    const startOn = Number(ws) as 0 | 1 | 6;
    return startOfWeek(date, { weekStartsOn: startOn });
  },
  getDay,
  locales,
});

const DragAndDropCalendar = resolveDragAndDrop(dragAndDropModule)(Calendar);

interface CalendarGridProps {
  accountId: string;
  accounts?: AccountSummary[];
  onSelectEvent: (event: CalendarEvent) => void;
  /** Opens the event editor directly (recurring events ask for scope first). */
  onEditEvent?: (event: CalendarEvent) => void;
  /** Asks which occurrences a change applies to; null means cancelled. */
  requestRecurringScope?: (event: CalendarEvent, mode: "edit" | "delete") => Promise<"single" | "all" | null>;
  onCreateEvent: (initialSummary?: string) => void;
  onReauthorize?: () => void;
}

interface RbcCalendarEvent extends RbcEvent {
  resource: CalendarEvent;
}

export function toRbcEvent(e: CalendarEvent, timezone: string): RbcCalendarEvent {
  let start: Date;
  let end: Date;

  if (e.all_day) {
    const [y, m, d] = e.dtstart.split("-").map(Number);
    start = new Date(y, m - 1, d);
    if (e.dtend) {
      const [ey, em, ed] = e.dtend.split("-").map(Number);
      end = new Date(ey, em - 1, ed);
    } else {
      end = new Date(y, m - 1, d + 1);
    }
  } else {
    const rawStart = new Date(e.dtstart);
    const rawEnd = e.dtend ? new Date(e.dtend) : rawStart;
    if (timezone === LOCAL_TIME_ZONE) {
      start = rawStart;
      end = rawEnd;
    } else {
      start = toZonedTime(rawStart, timezone);
      end = e.dtend ? toZonedTime(rawEnd, timezone) : start;
    }
  }

  return {
    title: e.summary || i18next.t("calendar.untitled"),
    start,
    end,
    allDay: e.all_day,
    resource: e,
  };
}

function roundTo15Minutes(date: Date): Date {
  const rounded = new Date(date);
  const minutes = rounded.getMinutes();
  const roundedMinutes = Math.round(minutes / 15) * 15;
  rounded.setMinutes(roundedMinutes, 0, 0);
  return rounded;
}

function readableTextColor(bg: string): string {
  const hex = bg.replace("#", "");
  if (hex.length !== 6) return "#fff";
  const r = parseInt(hex.slice(0, 2), 16);
  const g = parseInt(hex.slice(2, 4), 16);
  const b = parseInt(hex.slice(4, 6), 16);
  const luminance = (0.299 * r + 0.587 * g + 0.114 * b) / 255;
  return luminance > 0.6 ? "#1f2937" : "#ffffff";
}

function isRecurring(event: CalendarEvent): boolean {
  return !!(event.recurrence_rule || event.recurring_event_id);
}

export { isEventReadOnly };

export function formatEventRange(event: CalendarEvent, timeZone: string): string {
  const locale = mailIntlLocale();
  if (event.all_day) {
    const fmt = getAllDayFormatter(locale);
    const start = parseAllDayDate(event.dtstart);
    // dtend of an all-day event is exclusive.
    const lastDay = event.dtend ? subDays(parseAllDayDate(event.dtend), 1) : start;
    const startLabel = fmt.format(start);
    return lastDay > start ? `${startLabel} – ${fmt.format(lastDay)}` : startLabel;
  }
  const { day, time } = getEventRangeFormatters(locale, timeZone);
  const start = new Date(event.dtstart);
  const startLabel = `${day.format(start)} ${time.format(start)}`;
  if (!event.dtend) return startLabel;
  const end = new Date(event.dtend);
  return day.format(end) === day.format(start)
    ? `${startLabel} – ${time.format(end)}`
    : `${startLabel} – ${day.format(end)} ${time.format(end)}`;
}

interface CalendarEventContextValue {
  calendars: readonly { id: string; calendar_id: string; summary: string }[];
  readOnlyCalendarIds: Set<string>;
  selectedEventIdSet: Set<string>;
  selectedTimezone: string;
  eventsById: Map<string, CalendarEvent>;
  onSelectEvent: (event: CalendarEvent) => void;
  editEvent: (event: CalendarEvent) => void;
  deleteEvent: (event: CalendarEvent) => Promise<void>;
  handleDuplicateEvent: (id: string) => Promise<void> | void;
  handleExportIcsFile: (event: CalendarEvent) => Promise<void> | void;
  handleOpenInGoogleCalendar: (uid: string, calendarId: string) => Promise<void> | void;
  handleExportSelectedEvents: () => Promise<void> | void;
  handleDeleteSelectedEvents: () => Promise<void> | void;
  reloadEvents: () => Promise<void> | void;
  setSelectedEventIds: (ids: string[]) => void;
  toast: (type: "success" | "error" | "info" | "warning", message: string | StructuredMessage) => void;
}

const CalendarEventContext = createContext<CalendarEventContextValue | null>(null);

const CalendarGridEvent = memo(function CalendarGridEvent({ event }: { event: RbcCalendarEvent }) {
  const ctx = useContext(CalendarEventContext);
  const { t } = useTranslation();
  const [tooltipOpen, setTooltipOpen] = useState(false);
  if (!ctx) return null;

  const resource = event.resource;
  const recurring = isRecurring(resource);
  const isReadOnly = resource.google_calendar_id ? ctx.readOnlyCalendarIds.has(resource.google_calendar_id) : false;
  const attSummary = getAttendeeSummary(resource);
  const isBulk = ctx.selectedEventIdSet.has(resource.id) && ctx.selectedEventIdSet.size > 1;

  return (
    <ContextMenu>
      <ContextMenuTrigger asChild>
        <div className={`w-full h-full truncate focus:outline-none ${isReadOnly ? "opacity-80" : ""}`}>
          <Tooltip open={tooltipOpen} onOpenChange={setTooltipOpen}>
            <TooltipTrigger asChild>
              <div className="w-full h-full truncate text-xs font-medium flex items-center justify-between gap-1">
                <span className="truncate flex items-center gap-1">
                  {isReadOnly && <Lock size={11} className="shrink-0" aria-label={t("calendar.grid.readOnly")} />}
                  {resource.event_type === "outOfOffice" && <span className="text-[9px] font-bold text-status-warning-on bg-status-warning-container px-0.5 rounded shrink-0">{t("calendar.grid.oooBadge")}</span>}
                  {resource.event_type === "focusTime" && <span className="text-[9px] font-bold text-status-working-on bg-status-working-container px-0.5 rounded shrink-0">{t("calendar.grid.focusBadge")}</span>}
                  {event.title}
                </span>
                <div className="flex items-center gap-1 shrink-0">
                  {recurring && (
                    <Repeat size={11} className="opacity-75" aria-label={t("calendar.grid.recurring")} />
                  )}
                  {resource.hangout_link && (
                    <Video size={11} className="opacity-75" aria-label={t("calendar.grid.hasMeetLink")} />
                  )}
                  {attSummary && (
                    <span className="text-[9px] bg-muted/60 px-1 rounded select-none font-semibold text-muted-foreground" title={t("calendar.grid.attendeeSummary", { accepted: attSummary.accepted, declined: attSummary.declined, pending: attSummary.pending })}>
                      {t("calendar.grid.attendeeGoing", { accepted: attSummary.accepted, total: attSummary.accepted + attSummary.declined + attSummary.pending })}
                    </span>
                  )}
                </div>
              </div>
            </TooltipTrigger>
            {tooltipOpen && (
              <TooltipContent side="top" className="p-3 max-w-sm space-y-1 bg-popover text-popover-foreground border border-border shadow-md rounded-md z-50">
                <p className="font-semibold text-sm">{resource.summary || t("calendar.untitled")}</p>
                <p className="text-xs text-muted-foreground">
                  {formatEventRange(resource, ctx.selectedTimezone)}
                </p>
                {resource.location && (
                  <p className="text-xs flex items-center gap-1 text-muted-foreground">
                    <MapPin size={12} className="shrink-0" aria-hidden="true" /> {resource.location}
                  </p>
                )}
                {resource.description && (
                  <p className="text-xs text-muted-foreground border-t border-border/40 pt-1 mt-1 max-h-24 overflow-y-auto whitespace-pre-line">
                    {resource.description.slice(0, 200)}
                    {resource.description.length > 200 && "..."}
                  </p>
                )}
              </TooltipContent>
            )}
          </Tooltip>
        </div>
      </ContextMenuTrigger>
      <ContextMenuContent className="w-48 no-print z-[150]">
        {!isBulk ? (
          <>
            <ContextMenuItem onClick={() => ctx.onSelectEvent(resource)}>
              {t("calendar.grid.viewDetails")}
            </ContextMenuItem>
            <ContextMenuItem onClick={() => ctx.editEvent(resource)} disabled={isReadOnly}>
              {t("calendar.grid.editEvent")}
              <ContextMenuShortcut>E</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuItem onClick={() => void ctx.handleDuplicateEvent(resource.id)} disabled={isReadOnly}>
              <Copy size={14} className="mr-2" aria-hidden="true" />{t("calendar.duplicate")}
              <ContextMenuShortcut>C</ContextMenuShortcut>
            </ContextMenuItem>
            <ContextMenuItem onClick={() => void ctx.handleExportIcsFile(resource)}>
              <Download size={14} className="mr-2" aria-hidden="true" />{t("calendar.grid.exportIcs")}
            </ContextMenuItem>
            {resource.uid && (
              <ContextMenuItem onClick={() => void ctx.handleOpenInGoogleCalendar(resource.uid, resource.google_calendar_id || "")}>
                <Globe size={14} className="mr-2" aria-hidden="true" />{t("calendar.grid.openInGoogle")}
              </ContextMenuItem>
            )}
            <ContextMenuSeparator />
            <ContextMenuItem onClick={() => void ctx.deleteEvent(resource)} disabled={isReadOnly} className="text-destructive focus:bg-destructive/10 focus:text-destructive">
              <Trash2 size={14} className="mr-2" aria-hidden="true" />{t("common.delete")}
              <ContextMenuShortcut>{t("calendar.grid.deleteShortcut")}</ContextMenuShortcut>
            </ContextMenuItem>

            {ctx.calendars.length > 1 && (
              <>
                <ContextMenuSeparator />
                <ContextMenuSub>
                  <ContextMenuSubTrigger>{t("calendar.grid.changeCalendar")}</ContextMenuSubTrigger>
                  <ContextMenuSubContent className="w-48 z-[150]">
                    <ContextMenuRadioGroup
                      value={resource.google_calendar_id || ""}
                      onValueChange={async (newCalId) => {
                        if (newCalId && newCalId !== resource.google_calendar_id) {
                          try {
                            await api.updateCalendarEvent({
                              event_id: resource.id,
                              summary: resource.summary,
                              dtstart: resource.dtstart,
                              all_day: resource.all_day,
                              target_calendar_id: newCalId,
                            });
                            ctx.toast("success", t("calendar.grid.moved"));
                            void ctx.reloadEvents();
                          } catch (err) {
                            ctx.toast("error", errorToastMessage(err, tr("Couldn't move the event to that calendar.", "일정을 해당 캘린더로 옮기지 못했습니다.")));
                          }
                        }
                      }}
                    >
                      {ctx.calendars.map(cal => (
                        <ContextMenuRadioItem key={cal.id} value={cal.calendar_id}>
                          {cal.summary}
                        </ContextMenuRadioItem>
                      ))}
                    </ContextMenuRadioGroup>
                  </ContextMenuSubContent>
                </ContextMenuSub>
              </>
            )}
          </>
        ) : (
          <>
            <ContextMenuItem onClick={() => void ctx.handleExportSelectedEvents()}>
              <Download size={14} className="mr-2" aria-hidden="true" />{t("calendar.grid.exportMany", { count: ctx.selectedEventIdSet.size })}
            </ContextMenuItem>
            <ContextMenuItem onClick={() => void ctx.handleDeleteSelectedEvents()} className="text-destructive focus:bg-destructive/10 focus:text-destructive">
              <Trash2 size={14} className="mr-2" aria-hidden="true" />{t("calendar.grid.deleteMany", { count: ctx.selectedEventIdSet.size })}
              <ContextMenuShortcut>{t("calendar.grid.deleteShortcut")}</ContextMenuShortcut>
            </ContextMenuItem>

            {ctx.calendars.length > 1 && (
              <>
                <ContextMenuSeparator />
                <ContextMenuSub>
                  <ContextMenuSubTrigger>{t("calendar.grid.changeCalendarMany", { count: ctx.selectedEventIdSet.size })}</ContextMenuSubTrigger>
                  <ContextMenuSubContent className="w-48 z-[150]">
                    <ContextMenuRadioGroup
                      value=""
                      onValueChange={async (newCalId) => {
                        if (newCalId) {
                          try {
                            const ids = Array.from(ctx.selectedEventIdSet);
                            await Promise.all(ids.map(async (id) => {
                              const ev = ctx.eventsById.get(id);
                              if (ev) {
                                await api.updateCalendarEvent({
                                  event_id: ev.id,
                                  summary: ev.summary,
                                  dtstart: ev.dtstart,
                                  all_day: ev.all_day,
                                  target_calendar_id: newCalId,
                                });
                              }
                            }));
                            ctx.toast("success", t("calendar.grid.movedMany", { count: ids.length }));
                            void ctx.reloadEvents();
                            ctx.setSelectedEventIds([]);
                          } catch (err) {
                            ctx.toast("error", errorToastMessage(err, tr("Couldn't move the selected events.", "선택한 일정을 옮기지 못했습니다.")));
                          }
                        }
                      }}
                    >
                      {ctx.calendars.map(cal => (
                        <ContextMenuRadioItem key={cal.id} value={cal.calendar_id}>
                          {cal.summary}
                        </ContextMenuRadioItem>
                      ))}
                    </ContextMenuRadioGroup>
                  </ContextMenuSubContent>
                </ContextMenuSub>
              </>
            )}
          </>
        )}
      </ContextMenuContent>
    </ContextMenu>
  );
});

const getEventStart = (event: object): Date => (event as RbcCalendarEvent).start as Date;
const getEventEnd = (event: object): Date => (event as RbcCalendarEvent).end as Date;
const CALENDAR_COMPONENTS = { event: CalendarGridEvent as React.ComponentType<any> };

export function CalendarGrid({ accountId, accounts, onSelectEvent, onEditEvent, requestRecurringScope, onCreateEvent, onReauthorize }: CalendarGridProps) {
  const { t, i18n } = useTranslation();
  const { toast } = useToast();

  const [view, setView] = useState<"month" | "week" | "day" | "agenda" | "year">("month");
  const [date, setDate] = useState(new Date());

  const {
    events,
    calendars,
    categories,
    loading,
    syncing,
    reauthRequired,
    hideWeekends,
    weekStart,
    selectedTimezone,
    setSelectedTimezone,
    quickAddText,
    setQuickAddText,
    selectedEventIds,
    setSelectedEventIds,

    fetchEvents,
    reloadEvents,
    loadPreferences,
    handleRefresh,
    toggleCalendar,
    handleDuplicateEvent,
    handleExportIcsFile,
    handleDeleteEvent,
    handleSelectEvent,
    handleDeleteSelectedEvents,
    handleQuickAdd,
    quickAddPreview,
    workingHoursStart,
    workingHoursEnd,
  } = useCalendarClient({
    accountId,
    accounts,
    onSelectEvent,
    onCreateEvent,
    currentDate: date,
    currentView: view,
  });

  const weekStartsOn = (Number(weekStart) === 1 || Number(weekStart) === 6 ? Number(weekStart) : 0) as 0 | 1 | 6;
  const [isMobile, setIsMobile] = useState(false);
  const [altKeyPressed, setAltKeyPressed] = useState(false);

  /** Resolves the recurrence scope for grid actions; undefined = cancelled. */
  const resolveScope = useCallback(async (event: CalendarEvent, mode: "edit" | "delete") => {
    if (!isRecurring(event) || !requestRecurringScope) return { scope: undefined };
    const scope = await requestRecurringScope(event, mode);
    return scope ? { scope } : undefined;
  }, [requestRecurringScope]);

  const deleteEvent = useCallback(async (event: CalendarEvent) => {
    const resolved = await resolveScope(event, "delete");
    if (resolved) handleDeleteEvent(event.id, resolved.scope);
  }, [resolveScope, handleDeleteEvent]);

  const editEvent = useCallback((event: CalendarEvent) => {
    (onEditEvent ?? onSelectEvent)(event);
  }, [onEditEvent, onSelectEvent]);

  const handleNavigate = useCallback((action: "PREV" | "NEXT" | "TODAY") => {
    if (action === "TODAY") {
      setDate(new Date());
      return;
    }

    setDate((prev) => {
      switch (view) {
        case "month":
        case "agenda":
          return action === "PREV" ? subMonths(prev, 1) : addMonths(prev, 1);
        case "week":
          return action === "PREV" ? subWeeks(prev, 1) : addWeeks(prev, 1);
        case "day":
          return action === "PREV" ? subDays(prev, 1) : addDays(prev, 1);
        case "year":
          const yearDiff = action === "PREV" ? -1 : 1;
          const nextYear = new Date(prev);
          nextYear.setFullYear(nextYear.getFullYear() + yearDiff);
          return nextYear;
        default:
          return prev;
      }
    });
  }, [view]);

  useEffect(() => {
    const handleKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Alt") setAltKeyPressed(true);
      if (e.defaultPrevented || e.metaKey || e.ctrlKey || e.altKey) return;

      const target = e.target as HTMLElement;
      if (
        target.tagName === "INPUT" ||
        target.tagName === "TEXTAREA" ||
        target.tagName === "SELECT" ||
        target.isContentEditable ||
        document.querySelector('[role="dialog"], [role="alertdialog"], [aria-modal="true"]')
      ) {
        return;
      }

      if (selectedEventIds.length > 0) {
        const lastSelectedId = selectedEventIds[selectedEventIds.length - 1];
        const lastEvent = events.find((ev) => ev.id === lastSelectedId);
        const lastEventReadOnly = !!lastEvent && isEventReadOnly(lastEvent, calendars);
        
        if (e.key === "Delete" || e.key === "Backspace") {
          e.preventDefault();
          if (selectedEventIds.length > 1) {
            handleDeleteSelectedEvents();
          } else if (lastEvent && !lastEventReadOnly) {
            void deleteEvent(lastEvent);
          }
          return;
        } else if (e.key === "c" || e.key === "C") {
          e.preventDefault();
          if (lastEvent && !lastEventReadOnly) {
            void handleDuplicateEvent(lastSelectedId);
          }
          return;
        } else if (e.key === "e" || e.key === "E") {
          e.preventDefault();
          if (lastEvent && !lastEventReadOnly) {
            editEvent(lastEvent);
          }
          return;
        }
      }

      switch (e.key.toLowerCase()) {
        case "j":
          handleNavigate("NEXT");
          break;
        case "k":
          handleNavigate("PREV");
          break;
        case "t":
          handleNavigate("TODAY");
          break;
        case "n":
          onCreateEvent();
          break;
        case "m":
          setView("month");
          break;
        case "w":
          setView("week");
          break;
        case "d":
          setView("day");
          break;
        case "a":
          setView("agenda");
          break;
        case "y":
          setView("year");
          break;
        default:
          break;
      }
    };
    const handleKeyUp = (e: KeyboardEvent) => {
      if (e.key === "Alt") setAltKeyPressed(false);
    };
    window.addEventListener("keydown", handleKeyDown);
    window.addEventListener("keyup", handleKeyUp);
    return () => {
      window.removeEventListener("keydown", handleKeyDown);
      window.removeEventListener("keyup", handleKeyUp);
    };
  }, [selectedEventIds, events, calendars, deleteEvent, handleDeleteSelectedEvents, handleDuplicateEvent, editEvent, handleNavigate, onCreateEvent]);

  // The calendar sits in the mail pane, which can be narrower than the window.
  const paneWidth = useMailPaneWidth();
  useEffect(() => {
    if (paneWidth !== null) {
      setIsMobile(paneWidth < 640);
      return undefined;
    }
    const checkMobile = () => setIsMobile(window.innerWidth < 640);
    checkMobile();
    window.addEventListener("resize", checkMobile);
    return () => window.removeEventListener("resize", checkMobile);
  }, [paneWidth]);


  // Search states
  const [searchQuery, setSearchQuery] = useState("");
  const [searchResults, setSearchResults] = useState<CalendarEvent[]>([]);
  const [searchFocused, setSearchFocused] = useState(false);
  const [searching, setSearching] = useState(false);
  const [activeResultIndex, setActiveResultIndex] = useState(-1);

  const gmailAccounts = useMemo(
    () => (accounts ?? []).filter((a) => a.auth_type === "oauth2_gmail" || a.provider === "gmail"),
    [accounts],
  );
  const effectiveAccountId = accountId || gmailAccounts[0]?.id || "";

  useEffect(() => {
    void fetchEvents();
    void loadPreferences();
  }, [fetchEvents, loadPreferences, effectiveAccountId]);

  useEffect(() => {
    const handler = (e: Event) => {
      const detail = (e as CustomEvent).detail;
      if (typeof detail === "string" && detail !== effectiveAccountId) return;
      // Another surface mutated calendar state, so the TTL cache is stale.
      void reloadEvents();
    };
    window.addEventListener("calendar-events-changed", handler);
    return () => window.removeEventListener("calendar-events-changed", handler);
  }, [effectiveAccountId, reloadEvents]);

  useEffect(() => {
    const handler = () => {
      void loadPreferences();
      void fetchEvents();
    };
    window.addEventListener("calendar-preferences-changed", handler);
    return () => window.removeEventListener("calendar-preferences-changed", handler);
  }, [loadPreferences, fetchEvents]);


  // Debounced; only the latest query may write results, so a slow earlier
  // response (or one landing after the box was cleared) cannot overwrite them.
  const latestSearchRef = useRef("");
  const searchTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  useEffect(() => () => { if (searchTimerRef.current) clearTimeout(searchTimerRef.current); }, []);
  const handleSearchChange = useCallback((val: string) => {
    setSearchQuery(val);
    setActiveResultIndex(-1);
    latestSearchRef.current = val;
    if (searchTimerRef.current) clearTimeout(searchTimerRef.current);
    if (!val.trim()) {
      setSearchResults([]);
      setSearching(false);
      return;
    }
    setSearching(true);
    searchTimerRef.current = setTimeout(async () => {
      try {
        const results = await api.searchCalendarEvents(effectiveAccountId, val);
        if (latestSearchRef.current === val) setSearchResults(results);
      } catch (err) {
        if (latestSearchRef.current === val) {
          setSearchResults([]);
          toast("error", errorToastMessage(err, tr("Couldn't search calendar events.", "캘린더 일정을 검색하지 못했습니다.")));
        }
      } finally {
        if (latestSearchRef.current === val) setSearching(false);
      }
    }, 200);
  }, [effectiveAccountId, toast]);

  const openSearchResult = useCallback((ev: CalendarEvent) => {
    setDate(ev.all_day ? parseAllDayDate(ev.dtstart) : new Date(ev.dtstart));
    onSelectEvent(ev);
    handleSearchChange("");
  }, [onSelectEvent, handleSearchChange]);

  const handleSearchKeyDown = useCallback((e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      if (searchResults.length === 0) return;
      e.preventDefault();
      const step = e.key === "ArrowDown" ? 1 : -1;
      setActiveResultIndex((i) => (i + step + searchResults.length) % searchResults.length);
    } else if (e.key === "Enter") {
      const picked = searchResults[activeResultIndex] ?? (searchResults.length === 1 ? searchResults[0] : undefined);
      if (picked) {
        e.preventDefault();
        openSearchResult(picked);
      }
    } else if (e.key === "Escape" && searchQuery) {
      e.preventDefault();
      handleSearchChange("");
    }
  }, [searchResults, activeResultIndex, openSearchResult, searchQuery, handleSearchChange]);

  const rbcEvents = useMemo(() => events.map(e => toRbcEvent(e, selectedTimezone)), [events, selectedTimezone]);

  const categoryColorMap = useMemo(() => {
    const map = new Map<string, string>();
    for (const c of categories) {
      map.set(c.name.toLowerCase(), c.color);
    }
    return map;
  }, [categories]);

  const selectedEventIdSet = useMemo(() => new Set(selectedEventIds), [selectedEventIds]);

  const readOnlyCalendarIds = useMemo(() => {
    const set = new Set<string>();
    for (const cal of calendars) {
      if (isCalendarReadOnly(cal.calendar_id, calendars)) {
        set.add(cal.calendar_id);
      }
    }
    return set;
  }, [calendars]);

  const eventsById = useMemo(() => {
    const map = new Map<string, CalendarEvent>();
    for (const ev of events) {
      map.set(ev.id, ev);
    }
    return map;
  }, [events]);

  const eventPropGetter = useCallback((event: RbcEvent) => {
    const resource = (event as RbcCalendarEvent).resource;
    let bg = resource.color || resource.calendar_color || "#3b82f6";
    if (resource.category) {
      const color = categoryColorMap.get(resource.category.toLowerCase());
      if (color) bg = color;
    }

    const isSelected = selectedEventIdSet.has(resource.id);
    const style: React.CSSProperties = {
      outline: isSelected ? "3px solid var(--primary)" : undefined,
      outlineOffset: isSelected ? "1.5px" : undefined,
      zIndex: isSelected ? 15 : undefined,
    };

    // Focus time and out-of-office read as tonal fills from the theme's status tokens.
    if (resource.event_type === "focusTime") {
      style.backgroundColor = "rgb(var(--status-working-container-rgb))";
      style.color = "rgb(var(--status-working-on-container-rgb))";
      style.borderColor = "rgb(var(--status-working-border-rgb) / 0.35)";
    } else if (resource.event_type === "outOfOffice") {
      style.backgroundColor = "rgb(var(--status-warning-container-rgb))";
      style.color = "rgb(var(--status-warning-on-container-rgb))";
      style.borderColor = "rgb(var(--status-warning-border-rgb) / 0.35)";
    } else {
      style.backgroundColor = bg;
      style.color = readableTextColor(bg);
      style.borderColor = bg;
    }

    return { style };
  }, [categoryColorMap, selectedEventIdSet]);

  const slotPropGetter = useCallback((slotDate: Date) => {
    try {
      const hour = slotDate.getHours();
      const startParts = workingHoursStart.split(":");
      const endParts = workingHoursEnd.split(":");
      const startHour = startParts.length > 0 ? Number(startParts[0]) : 9;
      const endHour = endParts.length > 0 ? Number(endParts[0]) : 18;

      if (hour < startHour || hour >= endHour) {
        return {
          className: "non-work-hour",
          style: {
            backgroundColor: "rgba(0, 0, 0, 0.035)",
          }
        };
      }
    } catch (e) {
      console.error("Error in slotPropGetter", e);
    }
    return {};
  }, [workingHoursStart, workingHoursEnd]);

  type DropArgs = {
    event: RbcEvent;
    start: Date | string;
    end: Date | string;
    isAllDay?: boolean;
  };

  const handleEventDrop = useCallback(async ({ event, start, end, isAllDay }: DropArgs) => {
    const resource = (event as RbcCalendarEvent).resource;
    let dtstartStr = "";
    let dtendStr: string | undefined = undefined;

    const allDay = !!isAllDay;
    if (allDay) {
      const startDate = new Date(start);
      const endDate = new Date(end);
      dtstartStr = `${startDate.getFullYear()}-${String(startDate.getMonth() + 1).padStart(2, "0")}-${String(startDate.getDate()).padStart(2, "0")}`;
      dtendStr = `${endDate.getFullYear()}-${String(endDate.getMonth() + 1).padStart(2, "0")}-${String(endDate.getDate()).padStart(2, "0")}`;
    } else {
      dtstartStr = roundTo15Minutes(new Date(start)).toISOString();
      dtendStr = roundTo15Minutes(new Date(end)).toISOString();
    }

    try {
      if (altKeyPressed) {
        await api.createCalendarEvent({
          account_id: resource.account_id,
          summary: resource.summary,
          description: resource.description || undefined,
          dtstart: dtstartStr,
          dtend: dtendStr,
          location: resource.location || undefined,
          all_day: allDay,
          color: resource.color || undefined,
          time_zone: allDay ? undefined : selectedTimezone,
          calendar_id: resource.google_calendar_id || undefined,
          category: resource.category || undefined,
          travel_time_minutes: resource.travel_time_minutes || undefined,
          event_type: resource.event_type || undefined,
        });
        toast("success", t("calendar.grid.duplicatedByDrag"));
      } else {
        const resolved = await resolveScope(resource, "edit");
        if (!resolved) return;
        await api.updateCalendarEvent({
          event_id: resource.id,
          summary: resource.summary,
          description: resource.description || undefined,
          location: resource.location || undefined,
          dtstart: dtstartStr,
          dtend: dtendStr,
          all_day: allDay,
          time_zone: allDay ? undefined : selectedTimezone,
          edit_scope: resolved.scope,
        });
        toast("success", t("calendar.eventUpdated"));
      }
      await reloadEvents();
    } catch (err) {
      toast("error", errorToastMessage(err, tr("Couldn't update the event.", "일정을 수정하지 못했습니다.")));
    }
  }, [reloadEvents, t, toast, altKeyPressed, selectedTimezone, resolveScope]);

  type ResizeArgs = {
    event: RbcEvent;
    start: Date | string;
    end: Date | string;
  };

  const handleEventResize = useCallback(async ({ event, start, end }: ResizeArgs) => {
    const resource = (event as RbcCalendarEvent).resource;
    try {
      const resolved = await resolveScope(resource, "edit");
      if (!resolved) return;
      await api.updateCalendarEvent({
        event_id: resource.id,
        summary: resource.summary,
        description: resource.description || undefined,
        location: resource.location || undefined,
        dtstart: roundTo15Minutes(new Date(start)).toISOString(),
        dtend: roundTo15Minutes(new Date(end)).toISOString(),
        all_day: resource.all_day,
        time_zone: resource.all_day ? undefined : selectedTimezone,
        edit_scope: resolved.scope,
      });
      toast("success", t("calendar.eventUpdated"));
      await reloadEvents();
    } catch (err) {
      toast("error", errorToastMessage(err, tr("Couldn't update the event.", "일정을 수정하지 못했습니다.")));
    }
  }, [reloadEvents, t, toast, selectedTimezone]);

  const handleOpenInGoogleCalendar = async (externalId: string, calendarId: string) => {
    try {
      const url = getGoogleCalendarUrl(externalId, calendarId);
      openExternalUrl(url);
    } catch (err) {
      console.error("Failed to open external url", err);
    }
  };

  const handleExportSelectedEvents = async () => {
    if (selectedEventIds.length === 0) return;
    try {
      const parts: string[] = [];
      for (const id of selectedEventIds) {
        const ev = events.find(e => e.id === id);
        if (ev) {
          const calendarIds = ev.google_calendar_id ? [ev.google_calendar_id] : undefined;
          const icsData = await api.exportCalendarIcs(ev.account_id, calendarIds, ev.dtstart, ev.dtstart);
          const startIdx = icsData.indexOf("BEGIN:VEVENT");
          const endIdx = icsData.lastIndexOf("END:VEVENT");
          if (startIdx !== -1 && endIdx !== -1) {
            parts.push(icsData.substring(startIdx, endIdx + 10));
          }
        }
      }
      if (parts.length === 0) {
        toast("warning", t("calendar.grid.nothingToExport"));
        return;
      }
      const combined = [
        "BEGIN:VCALENDAR",
        "VERSION:2.0",
        "PRODID:-//Ferryx//Mail Calendar//EN",
        ...parts,
        "END:VCALENDAR"
      ].join("\r\n");

      const blob = new Blob([combined], { type: "text/calendar;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const link = document.createElement("a");
      link.href = url;
      link.setAttribute("download", `exported_events.ics`);
      document.body.appendChild(link);
      link.click();
      document.body.removeChild(link);
      URL.revokeObjectURL(url);
      toast("success", t("calendar.grid.exported", { count: parts.length }));
      setSelectedEventIds([]);
    } catch (err) {
      toast("error", errorToastMessage(err, tr("Couldn't export the selected events.", "선택한 일정을 내보내지 못했습니다.")));
    }
  };



  const toolbarLabel = useMemo(() => {
    const culture = i18n.language === "ko" ? "ko" : "en-US";
    const loc = culture === "ko" ? ko : enUS;

    switch (view) {
      case "month":
      case "agenda":
        return format(date, "MMMM yyyy", { locale: loc });
      case "week":
        return `${format(startOfWeek(date, { weekStartsOn: weekStartsOn }), "MMM d", { locale: loc })} - ${format(endOfWeek(date, { weekStartsOn: weekStartsOn }), "MMM d, yyyy", { locale: loc })}`;
      case "day":
        return format(date, "MMMM d, yyyy", { locale: loc });
      case "year":
        return format(date, "yyyy");
      default:
        return "";
    }
  }, [date, view, i18n.language]);

  const culture = i18n.language === "ko" ? "ko" : "en-US";

  const draggableAccessor = useCallback((event: any) => {
    const calId = (event as RbcCalendarEvent).resource.google_calendar_id;
    return !(calId ? readOnlyCalendarIds.has(calId) : false);
  }, [readOnlyCalendarIds]);

  const calendarEventContextValue = useMemo<CalendarEventContextValue>(() => ({
    calendars,
    readOnlyCalendarIds,
    selectedEventIdSet,
    selectedTimezone,
    eventsById,
    onSelectEvent,
    editEvent,
    deleteEvent,
    handleDuplicateEvent,
    handleExportIcsFile,
    handleOpenInGoogleCalendar,
    handleExportSelectedEvents,
    handleDeleteSelectedEvents,
    reloadEvents,
    setSelectedEventIds,
    toast,
  }), [
    calendars,
    readOnlyCalendarIds,
    selectedEventIdSet,
    selectedTimezone,
    eventsById,
    onSelectEvent,
    editEvent,
    deleteEvent,
    handleDuplicateEvent,
    handleExportIcsFile,
    handleOpenInGoogleCalendar,
    handleExportSelectedEvents,
    handleDeleteSelectedEvents,
    reloadEvents,
    setSelectedEventIds,
    toast,
  ]);

  return (
    <div className="flex h-full w-full min-w-0 flex-1 flex-row overflow-hidden bg-background">
      {/* Left panel for Mini Calendar and Filters */}
      <div className={cn("w-60 pointer-coarse:w-[22rem] flex-shrink-0 flex-col border-r border-border bg-card/15 p-4 space-y-6 overflow-y-auto", paneWidth === null ? "hidden lg:flex" : paneWidth >= 1024 ? "flex" : "hidden")}>
        <MiniCalendar value={date} onChange={setDate} events={events} weekStartsOn={weekStartsOn} />
        
        {calendars.length > 0 && (
          <div className="space-y-4 pt-2 border-t border-border/60">
            <span className="text-[11px] font-semibold text-muted-foreground uppercase tracking-wider">{t("calendar.filter.label")}</span>
            <div className="space-y-3">
              {(accounts || []).map((acc) => {
                const accCals = calendars.filter(c => c.account_id === acc.id);
                if (accCals.length === 0) return null;
                const isReauth = reauthRequired && acc.id === accountId;

                return (
                  <div key={acc.id} className="space-y-1">
                    <div className="flex items-center justify-between px-1 py-0.5">
                      <span className="text-[10px] font-semibold text-muted-foreground truncate max-w-[150px]" title={acc.email}>
                        {acc.email}
                      </span>
                      {isReauth && (
                        <span className="text-[10px] bg-status-warning-container text-status-warning-on border border-status-warning-border/30 px-1 rounded font-semibold shrink-0">
                          {t("calendar.grid.reauthRequired")}
                        </span>
                      )}
                    </div>
                    <div className="flex flex-col gap-0.5 pl-1">
                      {accCals.map((cal) => {
                        const color = cal.background_color || "#3b82f6";
                        const active = cal.visible;
                        const isReadOnly = isCalendarReadOnly(cal.calendar_id, calendars);

                        return (
                          <button
                            key={cal.id}
                            type="button"
                            onClick={() => void toggleCalendar(cal)}
                            className={`flex items-center gap-2 w-full text-left px-2 py-1.5 rounded-lg text-xs transition-colors hover:bg-surface-hover ${
                              active ? "text-foreground font-medium" : "text-muted-foreground line-through opacity-60"
                            }`}
                            title={cal.summary}
                          >
                            <span
                              className="inline-block h-3 w-3 rounded-md flex-shrink-0"
                              style={{ backgroundColor: active ? color : "transparent", border: `2px solid ${color}` }}
                            />
                            <span className="truncate flex-1">{cal.summary}</span>
                            {isReadOnly && (
                              <Lock size={11} className="shrink-0 text-muted-foreground opacity-60" aria-label={t("calendar.grid.readOnly")} />
                            )}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                );
              })}
            </div>
          </div>
        )}

        {/* Legend */}
        <div className="pt-2 border-t border-border/60 text-[10px] text-muted-foreground flex flex-wrap gap-x-3 gap-y-1">
          <span className="flex items-center gap-1"><span aria-hidden="true" className="inline-block h-2.5 w-2.5 rounded-sm bg-primary" />{t("calendar.grid.legendMeeting")}</span>
          <span className="flex items-center gap-1"><span aria-hidden="true" className="inline-block h-2.5 w-2.5 rounded-sm border border-status-working-border/35 bg-status-working-container" />{t("calendar.grid.legendFocus")}</span>
          <span className="flex items-center gap-1"><span aria-hidden="true" className="inline-block h-2.5 w-2.5 rounded-sm border border-status-warning-border/35 bg-status-warning-container" />{t("calendar.grid.legendOoo")}</span>
        </div>

        {/* Today Panel */}
        <TodayPanel events={events} onNavigateDate={setDate} />
      </div>

      {/* Main content grid */}
      <div className="flex flex-col flex-1 min-w-0 h-full overflow-hidden">
        {/* Header row */}
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-border px-4 py-3 flex-shrink-0">
          <h2 className="text-sm font-semibold text-foreground flex items-center gap-1.5">
            <CalendarIcon size={16} className="text-primary" />
            {t("calendar.title")}
          </h2>
          <div className="flex min-w-0 flex-1 flex-wrap items-center justify-end gap-2">
            {/* Search Input Box */}
            <div
              className="relative min-w-0 w-48 max-w-full sm:w-64"
              onFocus={() => setSearchFocused(true)}
              onBlur={(e) => {
                if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setSearchFocused(false);
              }}
            >
              <Search className="absolute left-2.5 top-1/2 -translate-y-1/2 text-muted-foreground" size={14} />
              <input
                type="text"
                role="combobox"
                aria-expanded={searchFocused && !!searchQuery.trim()}
                aria-controls="calendar-search-results"
                aria-autocomplete="list"
                aria-activedescendant={activeResultIndex >= 0 ? `calendar-search-result-${activeResultIndex}` : undefined}
                aria-label={t("calendar.searchPlaceholder")}
                placeholder={t("calendar.searchPlaceholder") || "Search events..."}
                value={searchQuery}
                onChange={(e) => handleSearchChange(e.target.value)}
                onKeyDown={handleSearchKeyDown}
                className={cn("w-full pl-8 pr-8 py-1.5 text-xs bg-muted/65 hover:bg-surface-hover text-foreground border border-border rounded-xl focus:outline-none focus:ring-1 focus:ring-primary focus:border-primary", isMobile && "min-h-11")}
              />
              {searchQuery && (
                <button
                  type="button"
                  onClick={() => handleSearchChange("")}
                  aria-label={t("calendar.clearSearch")}
                  className="absolute right-1 top-1/2 -translate-y-1/2 flex h-7 w-7 items-center justify-center rounded-md text-muted-foreground hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11"
                >
                  <X size={14} />
                </button>
              )}

              {searchFocused && searchQuery.trim() && (
                <div
                  id="calendar-search-results"
                  role="listbox"
                  aria-label={t("calendar.searchPlaceholder")}
                  className="absolute top-full left-0 right-0 mt-1 max-h-60 overflow-y-auto border border-border bg-popover text-popover-foreground rounded-lg shadow-lg z-50 p-1"
                >
                  {searchResults.length === 0 ? (
                    <p className="px-3 py-2 text-xs text-muted-foreground" role="status">
                      {searching ? t("common.loading") : t("common.noResults")}
                    </p>
                  ) : searchResults.map((ev, index) => (
                    <button
                      key={ev.id}
                      id={`calendar-search-result-${index}`}
                      type="button"
                      role="option"
                      aria-selected={index === activeResultIndex}
                      tabIndex={-1}
                      onMouseDown={(e) => e.preventDefault()}
                      onClick={() => openSearchResult(ev)}
                      className={cn(
                        "w-full text-left px-3 py-2 text-xs rounded-md hover:bg-surface-hover transition-colors flex flex-col gap-0.5 pointer-coarse:min-h-11",
                        index === activeResultIndex && "bg-surface-hover",
                      )}
                    >
                      <span className="font-semibold text-foreground truncate">{ev.summary || t("calendar.untitled")}</span>
                      <span className="text-[11px] text-muted-foreground">
                        {formatEventRange(ev, selectedTimezone)}
                        {ev.location ? ` · ${ev.location}` : ""}
                      </span>
                    </button>
                  ))}
                </div>
              )}
            </div>

            <Button
              variant="ghost"
              size="sm"
              className="pointer-coarse:w-11"
              onClick={() => window.print()}
              title={t("calendar.print") || "Print calendar"}
              aria-label={t("calendar.print") || "Print calendar"}
            >
              <Printer size={15} />
            </Button>
            <Button
              variant="ghost"
              size="sm"
              className="pointer-coarse:w-11"
              onClick={() => void handleRefresh()}
              disabled={syncing}
              aria-label={t("calendar.refresh")}
              title={t("calendar.refresh")}
            >
              <RefreshCw size={15} className={syncing ? "animate-spin" : ""} />
            </Button>
            <Button variant="default" size="sm" onClick={() => onCreateEvent()}>
              + {t("calendar.createEvent")}
            </Button>
          </div>
        </div>

        {/* Custom Navigation Toolbar */}
        <div className="flex flex-wrap items-center justify-between px-4 py-2 border-b border-border/45 bg-card/5 gap-2">
          <div className="flex items-center gap-1">
            <Button variant="ghost" size="sm" onClick={() => handleNavigate("TODAY")}>
              {t("calendar.today") || "Today"}
            </Button>
            <button
              type="button"
              onClick={() => handleNavigate("PREV")}
              aria-label={t("calendar.previousPeriod")}
              className="mail-pressable flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <ChevronLeft size={16} />
            </button>
            <button
              type="button"
              onClick={() => handleNavigate("NEXT")}
              aria-label={t("calendar.nextPeriod")}
              className="mail-pressable flex h-8 w-8 items-center justify-center rounded-md text-muted-foreground hover:bg-surface-hover hover:text-foreground pointer-coarse:h-11 pointer-coarse:w-11 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
            >
              <ChevronRight size={16} />
            </button>
            <span className="text-sm font-semibold text-foreground ml-2">
              {toolbarLabel}
            </span>
          </div>

          {/* Quick Add, Timezone, and Multi-select controls */}
          <div className="flex items-center flex-wrap gap-2 flex-1 max-w-xl justify-end">
            {selectedEventIds.length > 0 && (
              <div className="flex items-center gap-2 pr-2 border-r border-border/60">
                <span className="text-[10px] bg-primary/10 text-primary px-2 py-1 rounded font-semibold">
                  {t("calendar.grid.selected", { count: selectedEventIds.length })}
                </span>
                 <Button
                  variant="destructive"
                  size="sm"
                  onClick={handleDeleteSelectedEvents}
                  className="h-8 px-2 text-[10px]"
                >
                  {t("calendar.grid.deleteSelected")}
                </Button>
                {calendars.length > 1 && (
                  <select
                    aria-label={t("calendar.grid.moveSelectedTo")}
                    onChange={async (e) => {
                      const newCalId = e.target.value;
                      if (newCalId) {
                        try {
                          await Promise.all(selectedEventIds.map(async (id) => {
                            const ev = events.find(x => x.id === id);
                            if (ev) {
                              await api.updateCalendarEvent({
                                event_id: ev.id,
                                summary: ev.summary,
                                dtstart: ev.dtstart,
                                all_day: ev.all_day,
                                target_calendar_id: newCalId,
                              });
                            }
                          }));
                          toast("success", t("calendar.grid.movedMany", { count: selectedEventIds.length }));
                          void reloadEvents();
                          setSelectedEventIds([]);
                        } catch (err) {
                          toast("error", errorToastMessage(err, tr("Couldn't move the selected events.", "선택한 일정을 옮기지 못했습니다.")));
                        }
                      }
                      e.target.value = "";
                    }}
                    className="h-8 rounded-lg border border-input bg-background/50 px-2 text-[10px] focus:outline-none focus:ring-1 focus:ring-ring"
                  >
                    <option value="">{t("calendar.grid.moveSelectedTo")}</option>
                    {calendars.map(cal => (
                      <option key={cal.id} value={cal.calendar_id}>
                        {cal.summary}
                      </option>
                    ))}
                  </select>
                )}
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => void handleExportSelectedEvents()}
                  className="h-8 px-2 text-[10px]"
                >
                  {t("calendar.grid.exportIcs")}
                </Button>
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => setSelectedEventIds([])}
                  className="h-8 px-2 text-[10px]"
                >
                  {t("calendar.grid.deselect")}
                </Button>
              </div>
            )}

            <div className="flex flex-col gap-1 max-w-xs w-full">
              <form onSubmit={handleQuickAdd} className="flex items-center gap-1.5 w-full">
                <input
                  type="text"
                  value={quickAddText}
                  onChange={(e) => setQuickAddText(e.target.value)}
                  placeholder={t("calendar.grid.quickAddPlaceholder")}
                  aria-label={t("calendar.grid.quickAddLabel")}
                  className="flex h-8 w-full rounded-lg border border-input bg-transparent px-3 py-1 text-xs shadow-sm transition-colors placeholder:text-muted-foreground focus:outline-none focus:ring-1 focus:ring-ring"
                />
                <Button type="submit" size="sm" className="h-8 px-3 text-xs shrink-0 bg-primary/15 hover:bg-primary/25 border border-primary/35 text-foreground hover:text-foreground">
                  {t("calendar.grid.quickAdd")}
                </Button>
              </form>
              {quickAddPreview && (
                <div className="text-[10px] text-muted-foreground truncate max-w-xs px-1">
                  {t("calendar.grid.preview")} <span className="font-medium text-foreground">{quickAddPreview.summary}</span> · {quickAddPreview.start} · {quickAddPreview.end}
                  {quickAddPreview.location && ` · ${quickAddPreview.location}`}
                  {quickAddPreview.isAssumed && <span className="ml-1 text-status-warning-on font-semibold">{t("calendar.grid.assumedTime")}</span>}
                </div>
              )}
            </div>

            <div className="flex items-center gap-1">
              <select
                value={selectedTimezone}
                onChange={(e) => setSelectedTimezone(e.target.value)}
                aria-label={t("calendar.grid.displayTimeZone")}
                className="h-8 rounded-lg border border-input bg-background/50 px-2 text-xs focus:outline-none focus:ring-1 focus:ring-ring"
              >
                <option value={Intl.DateTimeFormat().resolvedOptions().timeZone}>{t("calendar.grid.localZone", { zone: Intl.DateTimeFormat().resolvedOptions().timeZone.split("/").pop() })}</option>
                <option value="UTC">UTC</option>
                <option value="America/New_York">{t("calendar.tz.newYork")}</option>
                <option value="Europe/London">{t("calendar.tz.london")}</option>
                <option value="Asia/Tokyo">{t("calendar.tz.tokyo")}</option>
                <option value="Asia/Seoul">{t("calendar.tz.seoul")}</option>
              </select>
            </div>
          </div>

          {isMobile ? (
            <div className="flex items-center border border-border rounded-xl overflow-hidden p-0.5 bg-muted/40">
              {(["day", "agenda"] as const).map((v) => (
                <button
                  key={v}
                  type="button"
                  onClick={() => setView(v)}
                  className={`px-3 py-1 text-xs font-medium rounded-lg transition-colors min-h-11 ${
                    view === v || (v === "day" && view !== "agenda")
                      ? "bg-background text-foreground shadow-sm"
                      : "text-muted-foreground hover:text-foreground hover:bg-surface-hover"
                  }`}
                >
                  {t(`calendar.view.${v}`)}
                </button>
              ))}
            </div>
          ) : (
            <div className="flex items-center border border-border rounded-xl overflow-hidden p-0.5 bg-muted/40">
              {(["month", "week", "day", "agenda", "year"] as const).map((v) => (
                <button
                  key={v}
                  type="button"
                  onClick={() => setView(v)}
                  className={`px-3 py-1 text-xs font-medium rounded-lg transition-colors pointer-coarse:min-h-11 ${
                    view === v
                      ? "bg-background text-foreground shadow-sm"
                      : "text-muted-foreground hover:text-foreground hover:bg-surface-hover"
                  }`}
                >
                  {t(`calendar.view.${v}`) || v.charAt(0).toUpperCase() + v.slice(1)}
                </button>
              ))}
            </div>
          )}
        </div>

        {reauthRequired && (
          <div className="border-b border-border bg-status-warning-container px-4 py-3 flex-shrink-0">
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
        )}

        {/* Content area: Grid or Year View */}
        <div className="flex-1 overflow-hidden relative">
          {view === "year" && !isMobile ? (
            <YearView
              date={date}
              onNavigate={setDate}
              onViewChange={setView}
              events={events}
              weekStartsOn={weekStartsOn}
            />
          ) : isMobile && view !== "agenda" ? (
            <MobileDayView
              date={date}
              onNavigate={setDate}
              events={events}
              onSelectEvent={(ev) => onSelectEvent?.(ev)}
            />
          ) : (
            <div className={`maho-rbc-wrap relative h-full p-3 ${hideWeekends ? 'calendar-hide-weekends' : ''} week-start-${weekStart}`}>
              <CalendarEventContext.Provider value={calendarEventContextValue}>
                <TooltipProvider delayDuration={300}>
                  <DragAndDropCalendar
                    key={`${weekStart}-${hideWeekends}`}
                    localizer={localizer}
                    culture={culture}
                    events={rbcEvents}
                    startAccessor={getEventStart}
                    endAccessor={getEventEnd}
                    view={isMobile ? "agenda" : view as any}
                    onView={(v) => { if (!isMobile) setView(v as any); }}
                    date={date}
                    onNavigate={setDate}
                    views={["month", "week", "day", "agenda"]}
                    style={{ height: "100%" }}
                    onSelectEvent={(rbcEvent, e) => handleSelectEvent((rbcEvent as RbcCalendarEvent).resource, e)}
                    eventPropGetter={eventPropGetter}
                    slotPropGetter={slotPropGetter}
                    onEventDrop={handleEventDrop}
                    onEventResize={handleEventResize}
                    draggableAccessor={draggableAccessor}
                    resizableAccessor={draggableAccessor}
                    resizable
                    selectable
                    step={15}
                    timeslots={4}
                    toolbar={false}
                    components={CALENDAR_COMPONENTS}
                  />
                </TooltipProvider>
              </CalendarEventContext.Provider>
            </div>
          )}

          {loading && (
            <div className="pointer-events-none absolute inset-0 flex items-center justify-center bg-background/50 z-20">
              <RefreshCw size={20} className="animate-spin text-muted-foreground" />
            </div>
          )}
        </div>
      </div>
    </div>
  );
}
