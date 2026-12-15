import { useState } from "react";
import { fromZonedTime, toZonedTime } from "date-fns-tz";
import { Search, Loader2, TriangleAlert } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import { isMailRateLimited } from "../../mail_errors";
import { useToast } from "../ui/Toast";
import { mailIntlLocale } from "../ui/utils";

interface SchedulingAssistantProps {
  accountId: string;
  attendees: string[];
  onPickSlot: (startIso: string, endIso: string) => void;
  durationMinutes: number;
  /** The event's own time zone: working hours and slot labels are read in it. */
  timeZone: string;
  /** The start the user entered (datetime-local in `timeZone`); the search begins there, never before now. */
  searchFrom?: string;
}

type FreeBusyItem = { start: string; end: string };
type FreeBusyResponse = {
  calendars?: Record<string, { busy: FreeBusyItem[]; errors?: Array<{ domain: string; reason: string }> }>;
};

const freeBusyCache: Record<string, { timestamp: number; data: FreeBusyResponse }> = {};

function ensureUtcMs(iso: string): number {
  const d = new Date(iso);
  return isNaN(d.getTime()) ? 0 : d.getTime();
}

function overlapsBusy(startMs: number, endMs: number, busy: FreeBusyItem[]): boolean {
  for (const b of busy) {
    const bs = ensureUtcMs(b.start);
    const be = ensureUtcMs(b.end);
    if (startMs < be && endMs > bs) return true;
  }
  return false;
}

function formatSlotLabel(startMs: number, endMs: number, timeZone: string): string {
  const time: Intl.DateTimeFormatOptions = { timeZone, hour: "numeric", minute: "2-digit", hour12: false };
  const start = new Intl.DateTimeFormat(mailIntlLocale(), { ...time, weekday: "short", month: "short", day: "numeric" }).format(new Date(startMs));
  const end = new Intl.DateTimeFormat(mailIntlLocale(), time).format(new Date(endMs));
  return `${start} – ${end}`;
}

function parseClockMinutes(value: string | null, fallbackHour: number): number {
  if (!value) return fallbackHour * 60;
  const [h, m] = value.split(":").map(Number);
  return Number.isFinite(h) ? h * 60 + (Number.isFinite(m) ? m : 0) : fallbackHour * 60;
}

function toIso(ms: number): string {
  return new Date(ms).toISOString();
}

export function SchedulingAssistant({ accountId, attendees, onPickSlot, durationMinutes, timeZone, searchFrom }: SchedulingAssistantProps) {
  const { toast } = useToast();
  const { t } = useTranslation();
  const [expanded, setExpanded] = useState(false);
  const [querying, setQuerying] = useState(false);
  const [suggestions, setSuggestions] = useState<Array<{ startMs: number; endMs: number }>>([]);
  const [warnings, setWarnings] = useState<string[]>([]);
  const [lastClickTime, setLastClickTime] = useState(0);

  const fetchWithRetry = async (
    fn: () => Promise<any>,
    retries = 3,
    delay = 1000
  ): Promise<any> => {
    try {
      return await fn();
    } catch (err) {
      if (isMailRateLimited(err) && retries > 0) {
        toast("warning", t("calendar.scheduling.rateLimited", { seconds: (delay / 1000).toFixed(1) }));
        await new Promise((resolve) => setTimeout(resolve, delay));
        return fetchWithRetry(fn, retries - 1, delay * 2);
      }
      throw err;
    }
  };

  const runQuery = async () => {
    if (attendees.length === 0) {
      toast("warning", t("calendar.scheduling.needAttendee"));
      return;
    }

    const nowTime = Date.now();
    if (nowTime - lastClickTime < 500) {
      return;
    }
    setLastClickTime(nowTime);

    try {
      setQuerying(true);
      setWarnings([]);

      let workStartMin = 9 * 60;
      let workEndMin = 18 * 60;
      let hideWeekends = false;

      try {
        workStartMin = parseClockMinutes(await api.getAppSetting("calendar.working_hours_start"), 9);
        workEndMin = parseClockMinutes(await api.getAppSetting("calendar.working_hours_end"), 18);
        hideWeekends = (await api.getAppSetting("calendar.hide_weekends")) === "true";
      } catch (err) {
        console.error("Failed to load settings in SchedulingAssistant", err);
      }

      const isWeekend = (day: number) => day === 0 || day === 6;
      const stepMinutes = Math.min(15, durationMinutes);
      const stepMs = stepMinutes * 60 * 1000;
      const earliest = Date.now() + 30 * 60 * 1000;
      const requested = searchFrom ? fromZonedTime(searchFrom, timeZone).getTime() : NaN;
      const fromMs = Number.isFinite(requested) ? Math.max(requested, earliest) : earliest;
      const timeMin = new Date(Math.ceil(fromMs / stepMs) * stepMs);
      const timeMax = new Date(timeMin.getTime() + 7 * 24 * 60 * 60 * 1000);

      const sortedAttendees = [...attendees].sort().join(",");
      const cacheKey = `${accountId}|${sortedAttendees}|${timeMin.toISOString()}|${timeMax.toISOString()}`;
      
      let raw: FreeBusyResponse;
      const cached = freeBusyCache[cacheKey];
      if (cached && Date.now() - cached.timestamp < 5 * 60 * 1000) {
        raw = cached.data;
      } else {
        raw = await fetchWithRetry(() =>
          api.googleCalendarFreeBusy(
            accountId,
            attendees,
            timeMin.toISOString(),
            timeMax.toISOString(),
          )
        ) as FreeBusyResponse;
        freeBusyCache[cacheKey] = {
          timestamp: Date.now(),
          data: raw,
        };
      }

      const warningEmails: string[] = [];
      const allBusy: FreeBusyItem[] = [];
      for (const [email, cal] of Object.entries(raw.calendars || {})) {
        if (cal.errors && cal.errors.length > 0) {
          warningEmails.push(email);
        }
        if (cal.busy) {
          allBusy.push(...cal.busy);
        }
      }

      if (warningEmails.length > 0) {
        setWarnings(warningEmails);
      }

      const durationMs = durationMinutes * 60 * 1000;
      const found: Array<{ startMs: number; endMs: number }> = [];
      let cursor = timeMin.getTime();
      const end = timeMax.getTime();

      while (cursor + durationMs <= end && found.length < 10) {
        // Wall-clock start and end in the event's zone, not the device's.
        const zonedStart = toZonedTime(new Date(cursor), timeZone);
        const zonedEnd = toZonedTime(new Date(cursor + durationMs), timeZone);
        const startMin = zonedStart.getHours() * 60 + zonedStart.getMinutes();
        const endMin = zonedEnd.getHours() * 60 + zonedEnd.getMinutes();
        const sameDay = zonedStart.toDateString() === zonedEnd.toDateString();
        const valid = sameDay
          && !(hideWeekends && isWeekend(zonedStart.getDay()))
          && startMin >= workStartMin
          && endMin <= workEndMin;

        if (valid) {
          if (!overlapsBusy(cursor, cursor + durationMs, allBusy)) {
            found.push({ startMs: cursor, endMs: cursor + durationMs });
          }
        }
        cursor += stepMs;
      }

      setSuggestions(found);
      if (found.length === 0) {
        toast("warning", t("calendar.scheduling.noSlot"));
      }
    } catch (err) {
      toast("error", err instanceof Error ? err.message : t("calendar.scheduling.queryFailed"));
    } finally {
      setQuerying(false);
    }
  };

  if (!expanded) {
    return (
      <button
        type="button"
        onClick={() => setExpanded(true)}
        className="flex items-center gap-1.5 self-start text-xs text-muted-foreground hover:text-foreground transition-colors pointer-coarse:min-h-11"
      >
        <Search size={12} aria-hidden="true" />
        {t("calendar.scheduling.open")}
      </button>
    );
  }

  return (
    <div className="rounded-md border border-border/60 bg-muted/30 p-3 space-y-2">
      <div className="flex items-center justify-between">
        <span className="text-xs font-medium text-foreground">{t("calendar.scheduling.title")}</span>
        <button
          type="button"
          onClick={() => setExpanded(false)}
          className="text-xs text-muted-foreground hover:text-foreground pointer-coarse:min-h-11 pointer-coarse:px-2"
        >
          {t("calendar.scheduling.hide")}
        </button>
      </div>

      {warnings.length > 0 && (
        <p className="flex items-start gap-1.5 text-[11px] text-status-warning-on font-medium bg-status-warning-container rounded-lg px-2.5 py-2 border border-status-warning-border/30">
          <TriangleAlert size={12} className="mt-px shrink-0" aria-hidden="true" /> {t("calendar.scheduling.cannotCheck", { addresses: warnings.join(", ") })}
        </p>
      )}

      <div className="flex items-center justify-between gap-2">
        <p className="text-xs text-muted-foreground">
          {t("calendar.scheduling.hint", { count: attendees.length, minutes: durationMinutes })}
        </p>
        <button
          type="button"
          onClick={() => void runQuery()}
          disabled={querying || attendees.length === 0}
          className="flex shrink-0 items-center gap-1 rounded-md bg-primary px-2.5 py-1 text-xs font-medium text-primary-foreground hover:bg-primary/90 disabled:opacity-50 pointer-coarse:min-h-11"
        >
          {querying ? <Loader2 size={12} className="animate-spin" aria-hidden="true" /> : <Search size={12} aria-hidden="true" />}
          {t("common.search")}
        </button>
      </div>

      {suggestions.length > 0 && (
        <div className="space-y-1 max-h-48 overflow-y-auto">
          {suggestions.map(({ startMs, endMs }) => (
            <button
              key={startMs}
              type="button"
              onClick={() => onPickSlot(toIso(startMs), toIso(endMs))}
              className="w-full text-left rounded-md bg-background/60 px-2 py-1.5 text-xs hover:bg-background/90 transition-colors focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring pointer-coarse:min-h-11"
            >
              {formatSlotLabel(startMs, endMs, timeZone)}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}
