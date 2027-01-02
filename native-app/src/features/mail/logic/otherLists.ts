import {
  type CalendarAccount,
  type CalendarApi,
  type CalendarEvent,
  type Clock,
  type OnboardingAccount,
  type OnboardingAccountsApi,
  parseCalendarEvents,
  parseCalendarSyncResult,
} from "./ports";

/* ---------- A. Calendar Event List ---------- */

export const CALENDAR_SKELETON_ROWS = 5;
export const CALENDAR_VIRTUALIZE_THRESHOLD = 50;
export const CALENDAR_OVERSCAN = 6;
export const CALENDAR_HEADER_HEIGHT_PX = 32;
export const CALENDAR_ROW_HEIGHT_PX = 64;

export type CalendarGroupKey = "today" | "upcoming" | "past";
export type RsvpBadgeVariant = "success" | "destructive" | "secondary";
export type CalendarLocale = "en" | "ko";

export interface CalendarEventGroup {
  readonly key: CalendarGroupKey;
  readonly events: readonly CalendarEvent[];
}

export function rsvpVariant(status: string | null | undefined): RsvpBadgeVariant | null {
  if (!status) return null;
  const normalized = status.toLowerCase();
  if (normalized === "accepted") return "success";
  if (normalized === "declined") return "destructive";
  return "secondary";
}

export function shouldVirtualizeCalendarEvents(loading: boolean, eventCount: number): boolean {
  return !loading && eventCount > CALENDAR_VIRTUALIZE_THRESHOLD;
}

const ALL_DAY_DATE_RE = /^(\d{4})-(\d{2})-(\d{2})/;

/**
 * Parses an all-day `dtstart` into local midnight.
 * Fixes contract defect: `Date.parse("YYYY-MM-DD")` interpreted all-day dates as UTC midnight,
 * mis-ordering all-day events relative to timed events in non-UTC timezones.
 */
export function parseAllDayLocalStartMs(dtstart: string): number {
  const match = ALL_DAY_DATE_RE.exec(dtstart);
  if (!match) return 0;
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const dt = new Date(year, month - 1, day, 0, 0, 0, 0);
  return Number.isFinite(dt.getTime()) ? dt.getTime() : 0;
}

export function parseCalendarEventStartMs(event: Pick<CalendarEvent, "dtstart" | "all_day">): number {
  if (event.all_day) {
    return parseAllDayLocalStartMs(event.dtstart);
  }
  const parsed = Date.parse(event.dtstart);
  return Number.isFinite(parsed) ? parsed : 0;
}

export function sortCalendarEvents(events: readonly CalendarEvent[]): readonly CalendarEvent[] {
  return events
    .map((event, index) => ({
      event,
      index,
      ts: parseCalendarEventStartMs(event),
    }))
    .sort((a, b) => a.ts - b.ts || a.index - b.index)
    .map((entry) => entry.event);
}

/**
 * Groups sorted events into `today`, `upcoming`, `past` (omitting empty groups).
 * Fixes contract defect: computes `todayEndMs` using local calendar `day + 1` rather than
 * `todayStartMs + 86400000`, avoiding DST 23h/25h day-length bugs.
 */
export function groupCalendarEvents(
  events: readonly CalendarEvent[],
  nowMs: number,
): readonly CalendarEventGroup[] {
  const now = new Date(nowMs);
  const todayStartMs = new Date(now.getFullYear(), now.getMonth(), now.getDate(), 0, 0, 0, 0).getTime();
  const todayEndMs = new Date(now.getFullYear(), now.getMonth(), now.getDate() + 1, 0, 0, 0, 0).getTime();

  const today: CalendarEvent[] = [];
  const upcoming: CalendarEvent[] = [];
  const past: CalendarEvent[] = [];

  for (const event of events) {
    const ts = parseCalendarEventStartMs(event);
    if (ts >= todayStartMs && ts < todayEndMs) {
      today.push(event);
    } else if (ts >= todayEndMs) {
      upcoming.push(event);
    } else {
      past.push(event);
    }
  }

  const groups: CalendarEventGroup[] = [];
  if (today.length > 0) groups.push({ key: "today", events: today });
  if (upcoming.length > 0) groups.push({ key: "upcoming", events: upcoming });
  if (past.length > 0) groups.push({ key: "past", events: past });
  return groups;
}

export function isGmailCalendarAccount(account: CalendarAccount): boolean {
  return account.auth_type === "oauth2_gmail" || account.provider === "gmail";
}

export type CalendarNotice =
  | { readonly kind: "warning"; readonly reason: "reauthorizeRequired" }
  | { readonly kind: "success"; readonly totalChanges: number }
  | { readonly kind: "error"; readonly message: string };

export type CalendarViewKind = "loading" | "error" | "empty" | "list";

export interface CalendarEventListState {
  readonly loading: boolean;
  readonly syncing: boolean;
  readonly events: readonly CalendarEvent[];
  readonly groups: readonly CalendarEventGroup[];
  readonly loadError: string | null;
  readonly reauthRequired: boolean;
  readonly view: CalendarViewKind;
  readonly showCreateButton: boolean;
  readonly virtualize: boolean;
  readonly lastNotice: CalendarNotice | null;
}

export interface CalendarEventListController {
  getState(): CalendarEventListState;
  subscribe(listener: () => void): () => void;
  fetchEvents(effectiveAccountId?: string): Promise<void>;
  syncGoogleCalendars(accounts: readonly CalendarAccount[], effectiveAccountId?: string): Promise<void>;
  handleCalendarEventsChanged(detail: unknown, effectiveAccountId?: string): Promise<void>;
}

function loadErrorFallback(locale: CalendarLocale): string {
  return locale === "ko"
    ? "캘린더 일정을 불러오지 못했습니다."
    : "Couldn't load calendar events.";
}

function syncErrorFallback(locale: CalendarLocale): string {
  return locale === "ko"
    ? "캘린더를 동기화하지 못했습니다."
    : "Couldn't sync the calendar.";
}

export function createCalendarEventListController(options: {
  readonly api: CalendarApi;
  readonly clock: Clock;
  readonly locale?: CalendarLocale;
}): CalendarEventListController {
  const { api, clock } = options;
  const locale: CalendarLocale = options.locale ?? "en";
  const listeners = new Set<() => void>();
  let requestSeq = 0;

  let loading = false;
  let syncing = false;
  let events: readonly CalendarEvent[] = [];
  let loadError: string | null = null;
  let reauthRequired = false;
  let lastNotice: CalendarNotice | null = null;

  function deriveState(): CalendarEventListState {
    let view: CalendarViewKind;
    if (loading) {
      view = "loading";
    } else if (loadError !== null && events.length === 0) {
      view = "error";
    } else if (events.length === 0) {
      view = "empty";
    } else {
      view = "list";
    }
    return {
      loading,
      syncing,
      events,
      groups: groupCalendarEvents(events, clock.now()),
      loadError,
      reauthRequired,
      view,
      showCreateButton: !loading,
      virtualize: shouldVirtualizeCalendarEvents(loading, events.length),
      lastNotice,
    };
  }

  let state = deriveState();

  function emit(): void {
    state = deriveState();
    for (const listener of [...listeners]) listener();
  }

  async function fetchEvents(effectiveAccountId?: string): Promise<void> {
    // Fixes contract defect: monotonic sequence guard discards stale responses on rapid account switches.
    const seq = ++requestSeq;
    loading = true;
    loadError = null;
    emit();

    try {
      const raw = await api.listCalendarEvents(effectiveAccountId);
      const parsed = parseCalendarEvents(raw);
      if (seq !== requestSeq) return;
      events = sortCalendarEvents(parsed);
      loading = false;
      loadError = null;
      emit();
    } catch {
      if (seq !== requestSeq) return;
      loading = false;
      loadError = loadErrorFallback(locale);
      emit();
    }
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    fetchEvents,
    async syncGoogleCalendars(accounts, effectiveAccountId) {
      if (syncing) return;
      syncing = true;
      lastNotice = null;
      emit();

      const gmailAccounts = accounts.filter(isGmailCalendarAccount);
      let needsReauth = false;
      let totalChanges = 0;

      try {
        // Runs sequentially per contract.
        for (const account of gmailAccounts) {
          const result = parseCalendarSyncResult(await api.syncGoogleCalendar(account.id));
          if (result.reauthorize_required) {
            needsReauth = true;
          }
          totalChanges += result.events_upserted + result.events_deleted;
        }

        if (needsReauth) {
          reauthRequired = true;
          lastNotice = { kind: "warning", reason: "reauthorizeRequired" };
          syncing = false;
          emit();
          return;
        }

        reauthRequired = false;
        if (totalChanges > 0) {
          lastNotice = { kind: "success", totalChanges };
        }
        syncing = false;
        emit();

        if (totalChanges > 0) {
          await fetchEvents(effectiveAccountId);
        }
      } catch {
        syncing = false;
        lastNotice = { kind: "error", message: syncErrorFallback(locale) };
        emit();
      }
    },
    async handleCalendarEventsChanged(detail, effectiveAccountId) {
      if (typeof detail === "string" && detail !== effectiveAccountId) {
        return;
      }
      await fetchEvents(effectiveAccountId);
    },
  };
}

/* ---------- B. Onboarding Accounts List ---------- */

export interface OnboardingAccountsState {
  readonly accounts: readonly OnboardingAccount[];
  readonly visible: boolean;
  readonly busy: boolean;
}

export interface OnboardingAccountsController {
  getState(): OnboardingAccountsState;
  subscribe(listener: () => void): () => void;
  setAccounts(accounts: readonly OnboardingAccount[]): void;
  /** Double-tap guarded account deletion. Returns `false` if already busy. */
  deleteAccount(account: OnboardingAccount): Promise<boolean>;
}

export function createOnboardingAccountsController(
  api: OnboardingAccountsApi,
  initialAccounts: readonly OnboardingAccount[] = [],
): OnboardingAccountsController {
  const listeners = new Set<() => void>();
  let accounts: readonly OnboardingAccount[] = [...initialAccounts];
  let busy = false;

  function buildState(): OnboardingAccountsState {
    return {
      accounts,
      visible: accounts.length > 0,
      busy,
    };
  }

  let state = buildState();

  function emit(): void {
    state = buildState();
    for (const listener of [...listeners]) listener();
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    setAccounts(nextAccounts) {
      accounts = [...nextAccounts];
      emit();
    },
    async deleteAccount(account) {
      if (busy) return false;
      busy = true;
      emit();
      try {
        await api.deleteAccount(account);
        return true;
      } finally {
        busy = false;
        emit();
      }
    },
  };
}
