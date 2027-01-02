import { useState } from "react";
import { fromZonedTime } from "date-fns-tz";
import { Search, Loader2, TriangleAlert } from "lucide-react";
import { useTranslation } from "react-i18next";
import * as api from "../../api";
import { isMailRateLimited } from "../../mail_errors";
import { errorToastMessage, useToast } from "../ui/Toast";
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

export type FreeBusyItem = { start: string; end: string };
type FreeBusyResponse = {
  calendars?: Record<string, { busy: FreeBusyItem[]; errors?: Array<{ domain: string; reason: string }> }>;
};

const FREE_BUSY_CACHE_TTL_MS = 5 * 60 * 1000;
const FREE_BUSY_CACHE_MAX = 32;
const freeBusyCache = new Map<string, { timestamp: number; data: FreeBusyResponse }>();

/** Clears the bounded free/busy LRU cache (used in tests). */
export function clearFreeBusyCache(): void {
  freeBusyCache.clear();
}

function getCachedFreeBusy(cacheKey: string, now: number): FreeBusyResponse | null {
  const cached = freeBusyCache.get(cacheKey);
  if (!cached) return null;
  if (now - cached.timestamp >= FREE_BUSY_CACHE_TTL_MS) {
    freeBusyCache.delete(cacheKey);
    return null;
  }
  // Refresh LRU recency
  freeBusyCache.delete(cacheKey);
  freeBusyCache.set(cacheKey, cached);
  return cached.data;
}

function setCachedFreeBusy(cacheKey: string, data: FreeBusyResponse, now: number): void {
  if (freeBusyCache.has(cacheKey)) {
    freeBusyCache.delete(cacheKey);
  } else if (freeBusyCache.size >= FREE_BUSY_CACHE_MAX) {
    const oldest = freeBusyCache.keys().next().value;
    if (oldest !== undefined) freeBusyCache.delete(oldest);
  }
  freeBusyCache.set(cacheKey, { timestamp: now, data });
}

export type BusyIntervalMs = readonly [startMs: number, endMs: number];

/**
 * Parses ISO busy blocks once into sorted, merged epoch-millisecond intervals so
 * slot overlap checks run in O(log B) / O(1) amortized instead of O(slots * B) Date parses.
 */
export function mergeBusyIntervals(busy: readonly FreeBusyItem[]): BusyIntervalMs[] {
  if (busy.length === 0) return [];
  const parsed: Array<[number, number]> = [];
  for (let i = 0; i < busy.length; i++) {
    const s = Date.parse(busy[i].start);
    const e = Date.parse(busy[i].end);
    if (!Number.isNaN(s) && !Number.isNaN(e) && s < e) parsed.push([s, e]);
  }
  if (parsed.length <= 1) return parsed;
  parsed.sort((a, b) => a[0] - b[0]);
  const merged: Array<[number, number]> = [parsed[0]];
  for (let i = 1; i < parsed.length; i++) {
    const prev = merged[merged.length - 1];
    const curr = parsed[i];
    if (curr[0] <= prev[1]) {
      if (curr[1] > prev[1]) prev[1] = curr[1];
    } else {
      merged.push(curr);
    }
  }
  return merged;
}

const WALL_CLOCK_FMT_MAX = 16;
const wallClockFmtCache = new Map<string, Intl.DateTimeFormat>();
const slotLabelFmtCache = new Map<string, { startFmt: Intl.DateTimeFormat; endFmt: Intl.DateTimeFormat }>();

function getWallClockFormatter(timeZone: string): Intl.DateTimeFormat {
  let fmt = wallClockFmtCache.get(timeZone);
  if (fmt) return fmt;
  if (wallClockFmtCache.size >= WALL_CLOCK_FMT_MAX) {
    const oldest = wallClockFmtCache.keys().next().value;
    if (oldest !== undefined) wallClockFmtCache.delete(oldest);
  }
  fmt = new Intl.DateTimeFormat("en-US", {
    timeZone,
    year: "numeric",
    month: "2-digit",
    day: "2-digit",
    weekday: "short",
    hour: "2-digit",
    minute: "2-digit",
    hourCycle: "h23",
  });
  wallClockFmtCache.set(timeZone, fmt);
  return fmt;
}

function readWallClock(ms: number, fmt: Intl.DateTimeFormat): { dayKey: string; isWeekend: boolean; minutes: number } {
  const parts = fmt.formatToParts(ms);
  let year = "";
  let month = "";
  let day = "";
  let weekday = "";
  let hour = 0;
  let minute = 0;
  for (let i = 0; i < parts.length; i++) {
    const p = parts[i];
    switch (p.type) {
      case "year": year = p.value; break;
      case "month": month = p.value; break;
      case "day": day = p.value; break;
      case "weekday": weekday = p.value; break;
      case "hour": {
        const h = Number(p.value);
        hour = h === 24 ? 0 : h;
        break;
      }
      case "minute": minute = Number(p.value); break;
    }
  }
  return {
    dayKey: `${year}-${month}-${day}`,
    isWeekend: weekday === "Sat" || weekday === "Sun",
    minutes: hour * 60 + minute,
  };
}

export function findAvailableSlots(params: {
  timeMinMs: number;
  timeMaxMs: number;
  durationMs: number;
  stepMs: number;
  timeZone: string;
  workStartMin: number;
  workEndMin: number;
  hideWeekends: boolean;
  busy: readonly FreeBusyItem[];
  maxResults?: number;
}): Array<{ startMs: number; endMs: number }> {
  const {
    timeMinMs,
    timeMaxMs,
    durationMs,
    stepMs,
    timeZone,
    workStartMin,
    workEndMin,
    hideWeekends,
    busy,
    maxResults = 10,
  } = params;

  const mergedBusy = mergeBusyIntervals(busy);
  const fmt = getWallClockFormatter(timeZone);
  const found: Array<{ startMs: number; endMs: number }> = [];
  let cursor = timeMinMs;
  let busyIdx = 0;

  while (cursor + durationMs <= timeMaxMs && found.length < maxResults) {
    const slotEnd = cursor + durationMs;

    // Sweep-line pointer advance: skip merged busy intervals ending at or before `cursor`.
    while (busyIdx < mergedBusy.length && mergedBusy[busyIdx][1] <= cursor) {
      busyIdx++;
    }
    // Check overlap BEFORE formatting wall-clock times (O(1) rejection for busy slots!).
    if (busyIdx < mergedBusy.length && mergedBusy[busyIdx][0] < slotEnd) {
      cursor += stepMs;
      continue;
    }

    const startWall = readWallClock(cursor, fmt);
    if (
      !(hideWeekends && startWall.isWeekend) &&
      startWall.minutes >= workStartMin &&
      startWall.minutes < workEndMin
    ) {
      const endWall = readWallClock(slotEnd, fmt);
      if (startWall.dayKey === endWall.dayKey && endWall.minutes <= workEndMin) {
        found.push({ startMs: cursor, endMs: slotEnd });
      }
    }
    cursor += stepMs;
  }

  return found;
}

function formatSlotLabel(startMs: number, endMs: number, timeZone: string): string {
  const locale = mailIntlLocale();
  const key = `${locale}|${timeZone}`;
  let pair = slotLabelFmtCache.get(key);
  if (!pair) {
    if (slotLabelFmtCache.size >= WALL_CLOCK_FMT_MAX) {
      const oldest = slotLabelFmtCache.keys().next().value;
      if (oldest !== undefined) slotLabelFmtCache.delete(oldest);
    }
    const time: Intl.DateTimeFormatOptions = { timeZone, hour: "numeric", minute: "2-digit", hour12: false };
    pair = {
      startFmt: new Intl.DateTimeFormat(locale, { ...time, weekday: "short", month: "short", day: "numeric" }),
      endFmt: new Intl.DateTimeFormat(locale, time),
    };
    slotLabelFmtCache.set(key, pair);
  }
  return `${pair.startFmt.format(startMs)} – ${pair.endFmt.format(endMs)}`;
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
        const [startSetting, endSetting, hideWeekendsSetting] = await Promise.all([
          api.getAppSetting("calendar.working_hours_start"),
          api.getAppSetting("calendar.working_hours_end"),
          api.getAppSetting("calendar.hide_weekends"),
        ]);
        workStartMin = parseClockMinutes(startSetting, 9);
        workEndMin = parseClockMinutes(endSetting, 18);
        hideWeekends = hideWeekendsSetting === "true";
      } catch (err) {
        console.error("Failed to load settings in SchedulingAssistant", err);
      }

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
      const cached = getCachedFreeBusy(cacheKey, Date.now());
      if (cached) {
        raw = cached;
      } else {
        raw = await fetchWithRetry(() =>
          api.googleCalendarFreeBusy(
            accountId,
            attendees,
            timeMin.toISOString(),
            timeMax.toISOString(),
          )
        ) as FreeBusyResponse;
        setCachedFreeBusy(cacheKey, raw, Date.now());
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
      const found = findAvailableSlots({
        timeMinMs: timeMin.getTime(),
        timeMaxMs: timeMax.getTime(),
        durationMs,
        stepMs,
        timeZone,
        workStartMin,
        workEndMin,
        hideWeekends,
        busy: allBusy,
        maxResults: 10,
      });

      setSuggestions(found);
      if (found.length === 0) {
        toast("warning", t("calendar.scheduling.noSlot"));
      }
    } catch (err) {
      toast("error", errorToastMessage(err, t("calendar.scheduling.queryFailed")));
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
