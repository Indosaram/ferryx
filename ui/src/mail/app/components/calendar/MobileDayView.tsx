import React, { useState, useMemo } from "react";
import type { CalendarEvent } from "../../types";
import { format, addDays, subDays, isToday } from "date-fns";
import { useTranslation } from "react-i18next";
import { parseAllDayDate } from "../../utils/calendarDate";
import { ChevronLeft, ChevronRight, MapPin } from "lucide-react";

interface MobileDayViewProps {
  date: Date;
  onNavigate: (date: Date) => void;
  events: CalendarEvent[];
  onSelectEvent: (event: CalendarEvent) => void;
}

const HOURS = Array.from({ length: 24 }, (_, i) => i);

function toLocalDayKey(d: Date): string {
  const y = d.getFullYear();
  const m = d.getMonth() + 1;
  const day = d.getDate();
  return `${y}-${m < 10 ? "0" : ""}${m}-${day < 10 ? "0" : ""}${day}`;
}

export function MobileDayView({ date, onNavigate, events, onSelectEvent }: MobileDayViewProps) {
  const { t } = useTranslation();
  const [touchStart, setTouchStart] = useState<number | null>(null);

  const eventsByDay = useMemo(() => {
    const map = new Map<string, CalendarEvent[]>();
    for (const e of events) {
      if (!e.dtstart) continue;
      // Convert dtstart to local Date first to match local day boundaries
      const d = new Date(e.dtstart.includes("T") ? e.dtstart : `${e.dtstart}T00:00:00`);
      if (Number.isNaN(d.getTime())) continue;
      const key = toLocalDayKey(d);
      const bucket = map.get(key);
      if (bucket) bucket.push(e);
      else map.set(key, [e]);
    }
    for (const bucket of map.values()) {
      if (bucket.length > 1) {
        bucket.sort((a, b) => (a.dtstart < b.dtstart ? -1 : a.dtstart > b.dtstart ? 1 : 0));
      }
    }
    return map;
  }, [events]);

  const dayEvents = useMemo(() => {
    return eventsByDay.get(toLocalDayKey(date)) ?? [];
  }, [eventsByDay, date]);

  const handleTouchStart = (e: React.TouchEvent) => {
    setTouchStart(e.targetTouches[0].clientX);
  };

  const handleTouchEnd = (e: React.TouchEvent) => {
    if (touchStart === null) return;
    const touchEnd = e.changedTouches[0].clientX;
    const diff = touchStart - touchEnd;

    // Threshold of 50px for swipe
    if (diff > 50) {
      onNavigate(addDays(date, 1));
    } else if (diff < -50) {
      onNavigate(subDays(date, 1));
    }
    setTouchStart(null);
  };

  return (
    <div
      onTouchStart={handleTouchStart}
      onTouchEnd={handleTouchEnd}
      className="flex flex-col h-full bg-background select-none overflow-hidden"
    >
      <div className="flex items-center justify-between p-3 border-b border-border bg-muted/20">
        <button
          onClick={() => onNavigate(subDays(date, 1))}
          aria-label={t("calendar.previousDay")}
          className="mail-pressable flex h-11 w-11 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <ChevronLeft size={16} />
        </button>
        <span className="text-sm font-semibold text-foreground">
          {format(date, "EEEE, MMMM d, yyyy")}
        </span>
        <button
          onClick={() => onNavigate(addDays(date, 1))}
          aria-label={t("calendar.nextDay")}
          className="mail-pressable flex h-11 w-11 items-center justify-center rounded-lg text-muted-foreground hover:bg-surface-hover hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <ChevronRight size={16} />
        </button>
      </div>

      <div className="flex-1 overflow-y-auto relative p-2">
        {HOURS.map((hour) => {
          const formattedHour = `${String(hour).padStart(2, "0")}:00`;
          return (
            <div key={hour} className="flex border-b border-border/40 h-16 relative">
              <span className="w-12 text-xs text-muted-foreground pt-1 pr-2 text-right">
                {formattedHour}
              </span>
              <div className="flex-1 relative" />
            </div>
          );
        })}

        {dayEvents.map((ev) => {
          const startDate = parseAllDayDate(ev.dtstart);
          const startHour = startDate.getHours();
          const startMin = startDate.getMinutes();

          const endDate = ev.dtend ? parseAllDayDate(ev.dtend) : new Date(startDate.getTime() + 60 * 60 * 1000);
          let durationHours = (endDate.getTime() - startDate.getTime()) / (1000 * 60 * 60);
          if (durationHours <= 0) durationHours = 1;

          const topPos = startHour * 64 + (startMin / 60) * 64 + 8;
          const heightPos = durationHours * 64 - 4;

          return (
            <button
              key={ev.id}
              onClick={() => onSelectEvent(ev)}
              className="absolute left-14 right-4 rounded-md border border-primary/20 bg-primary/10 hover:bg-primary/15 text-left p-2 transition-colors flex flex-col justify-between overflow-hidden shadow-sm"
              style={{
                top: `${topPos}px`,
                height: `${heightPos}px`,
              }}
            >
              <div>
                <p className="text-xs font-semibold truncate text-foreground">
                  {ev.summary || t("calendar.untitled")}
                </p>
                {ev.location && (
                  <p className="flex items-center gap-1 text-xs text-muted-foreground truncate">
                    <MapPin size={10} className="shrink-0" aria-hidden="true" /> {ev.location}
                  </p>
                )}
              </div>
              <span className="text-[9px] text-primary/80 font-medium">
                {format(startDate, "HH:mm")} - {format(endDate, "HH:mm")}
              </span>
            </button>
          );
        })}

        {dayEvents.length === 0 && (
          <div className="absolute inset-0 flex items-center justify-center pointer-events-none">
            <p className="text-xs text-muted-foreground">{isToday(date) ? t("calendar.noEventsToday") : t("calendar.noEventsOnDay")}</p>
          </div>
        )}
      </div>
    </div>
  );
}
