import { mailError, needsSignIn } from "../mail/data/errors";
import type { MailEvent } from "../mail/data/events";
import {
  buildReadOnlyCalendarIdSet,
  getWritableSelectedEvents,
  isEventReadOnly,
  isEventRecurring,
  resolveEffectiveAccountId,
  toServerTimestamps,
} from "./logic";
import {
  buildCombinedIcs,
  buildGoogleCalendarUrl,
  extractVEvents,
  parseAllDayDate,
  parseCalendarEventsResponse,
  parseIcsResponse,
  parsePreferencesPatch,
  parseWeekStart,
} from "./parsing";
import { type CalendarAction, calendarReducer, createInitialCalendarState } from "./reducer";
import type {
  CalendarClock,
  CalendarEffects,
  CalendarEvent,
  CalendarInfo,
  CalendarState,
  CalendarStorage,
  CalendarStorageKeys,
  CalendarTimingConfig,
  CalendarTransport,
  CreateCalendarEventInput,
  DeleteCalendarEventInput,
  IdGenerator,
  OfflineMutation,
  RecurringEditScope,
  RecurringPromptMode,
  RecurringScopePrompter,
  TimezoneConverter,
  ToastFallback,
  UpdateCalendarEventInput,
} from "./types";

const DEFAULT_TIMING: CalendarTimingConfig = {
  searchDebounceMs: 200,
  tooltipDelayMs: 300,
  queueRetryBaseMs: 1_000,
  queueRetryMaxMs: 30_000,
  queueMaxAttempts: 5,
};

const NON_RETRYABLE_CODES = new Set([
  "MAIL_AUTH_REQUIRED",
  "MAIL_OWNER_ONLY",
  "MAIL_UNSUPPORTED",
  "CALENDAR_INVALID_RESPONSE",
  "INVALID_ARGUMENT",
  "FORBIDDEN",
  "NOT_FOUND",
]);

function isRetryableError(error: unknown): boolean {
  const err = mailError(error);
  if (needsSignIn(err)) return false;
  if (NON_RETRYABLE_CODES.has(err.code)) return false;
  const status = typeof err.details.status === "number" ? err.details.status : undefined;
  if (status !== undefined && status >= 400 && status < 500 && status !== 408 && status !== 429) {
    return false;
  }
  return true;
}

export interface CalendarControllerPorts {
  readonly clock: CalendarClock;
  readonly transport: CalendarTransport;
  readonly storage: CalendarStorage;
  readonly storageKeys: CalendarStorageKeys;
  readonly tz: TimezoneConverter;
  readonly effects: CalendarEffects;
  readonly ids: IdGenerator;
  readonly scopePrompter?: RecurringScopePrompter;
  readonly timing?: Partial<CalendarTimingConfig>;
  readonly initialAccountId?: string;
  readonly initialPaneWidth?: number | null;
  readonly initialWindowWidth?: number;
  readonly initialOnline?: boolean;
}

export interface CalendarController {
  getState(): CalendarState;
  subscribe(listener: () => void): () => void;
  dispatch(action: CalendarAction): void;
  reloadEvents(): Promise<void>;
  loadPreferences(): Promise<void>;
  refresh(): Promise<void>;
  setSearchQuery(query: string): void;
  openSearchResult(event: CalendarEvent): void;
  dropEvent(event: CalendarEvent, start: Date, end: Date, isAllDay: boolean): Promise<void>;
  resizeEvent(event: CalendarEvent, start: Date, end: Date): Promise<void>;
  changeEventCalendar(event: CalendarEvent, targetCalendarId: string): Promise<void>;
  bulkChangeCalendar(targetCalendarId: string): Promise<void>;
  deleteEvent(event: CalendarEvent): Promise<void>;
  bulkDeleteSelected(): Promise<void>;
  duplicateEvent(event: CalendarEvent): Promise<void>;
  exportSelectedEventsIcs(): Promise<void>;
  openInGoogleCalendar(event: CalendarEvent): Promise<void>;
  toggleCalendar(calendar: CalendarInfo): Promise<void>;
  submitQuickAdd(): Promise<void>;
  handleSyncEvent(kind: "calendar-events-changed" | "calendar-preferences-changed", detail?: unknown): Promise<void>;
  handleMailEvent(event: MailEvent): void;
  setOnline(online: boolean): void;
  flushOfflineQueue(): Promise<void>;
  dispose(): void;
}

export function createCalendarController(ports: CalendarControllerPorts): CalendarController {
  const timing: CalendarTimingConfig = { ...DEFAULT_TIMING, ...ports.timing };
  const storedWeekStart = parseWeekStart(ports.storage.getItem(ports.storageKeys.weekStart) ?? "0");

  let state: CalendarState = createInitialCalendarState({
    now: new Date(ports.clock.now()),
    localTimezone: ports.tz.localTimezone(),
    weekStart: storedWeekStart,
    paneWidth: ports.initialPaneWidth,
    windowWidth: ports.initialWindowWidth,
    accountId: ports.initialAccountId,
    isOnline: ports.initialOnline ?? true,
  });

  const listeners = new Set<() => void>();
  let cancelSearchTimer: () => void = () => {};
  let cancelQueueTimer: () => void = () => {};
  let latestSearchQuery = "";
  let reloadSeq = 0;
  let flushingQueue = false;
  let disposed = false;

  const dispatch = (action: CalendarAction): void => {
    if (disposed) return;
    const next = calendarReducer(state, action);
    if (next === state) return;
    state = next;
    for (const listener of [...listeners]) listener();
  };

  const effectiveAccountId = (): string => resolveEffectiveAccountId(state.accountId, state.accounts);

  /**
   * Double-tap / in-flight guard (fixes Defect #17).
   */
  async function withInFlightGuard(lockKey: string, work: () => Promise<void>): Promise<void> {
    if (disposed || state.inFlightActions.includes(lockKey)) return;
    dispatch({ type: "ACTION_STARTED", key: lockKey });
    try {
      await work();
    } finally {
      dispatch({ type: "ACTION_FINISHED", key: lockKey });
    }
  }

  function handleTransportError(error: unknown, toastKey: string, fallback: ToastFallback): void {
    const err = mailError(error);
    dispatch({ type: "SET_ERROR", error: err });
    if (needsSignIn(err)) {
      dispatch({ type: "SET_REAUTH_REQUIRED", reauthRequired: true });
    }
    ports.effects.toast("error", toastKey, fallback);
  }

  async function resolveScope(
    event: CalendarEvent,
    mode: RecurringPromptMode,
  ): Promise<{ readonly scope: RecurringEditScope | undefined } | null> {
    if (!isEventRecurring(event) || !ports.scopePrompter) {
      return { scope: undefined };
    }
    const scope = await ports.scopePrompter.requestScope(event, mode);
    return scope ? { scope } : null;
  }

  async function executeMutationNow(mutation: OfflineMutation): Promise<void> {
    switch (mutation.kind) {
      case "create":
        await ports.transport.createCalendarEvent(mutation.payload);
        return;
      case "update":
        await ports.transport.updateCalendarEvent(mutation.payload);
        return;
      case "delete":
        await ports.transport.deleteCalendarEvent(mutation.payload);
        return;
    }
  }

  /**
   * Sends a mutation idempotently; queues it when offline or when a retryable network error occurs
   * while offline. Returns `"sent"` or `"queued"`.
   */
  async function sendOrQueue(
    mutation: OfflineMutation,
    errorToastKey: string,
    errorFallback: ToastFallback,
  ): Promise<"sent" | "queued" | "failed"> {
    if (!state.isOnline || state.offlineQueue.length > 0) {
      dispatch({ type: "ENQUEUE_OFFLINE_MUTATION", mutation });
      if (state.isOnline) {
        void flushOfflineQueue();
      }
      return "queued";
    }

    try {
      await executeMutationNow(mutation);
      return "sent";
    } catch (error) {
      if (!state.isOnline && isRetryableError(error)) {
        dispatch({ type: "ENQUEUE_OFFLINE_MUTATION", mutation });
        return "queued";
      }
      handleTransportError(error, errorToastKey, errorFallback);
      return "failed";
    }
  }

  async function reloadEvents(): Promise<void> {
    const seq = ++reloadSeq;
    const accId = effectiveAccountId();
    dispatch({ type: "SET_LOADING", loading: true });
    try {
      const raw = await ports.transport.fetchEvents(accId);
      if (disposed || seq !== reloadSeq) return;
      const { events } = parseCalendarEventsResponse(raw);
      dispatch({ type: "SET_EVENTS", events });
    } catch (error) {
      if (!disposed && seq === reloadSeq) {
        handleTransportError(error, "calendar.loadFailed", {
          en: "Couldn't load calendar events.",
          ko: "캘린더 일정을 불러오지 못했습니다.",
        });
      }
    } finally {
      if (seq === reloadSeq) {
        dispatch({ type: "SET_LOADING", loading: false });
      }
    }
  }

  async function loadPreferences(): Promise<void> {
    try {
      const raw = await ports.transport.loadPreferences();
      if (disposed) return;
      const patch = parsePreferencesPatch(raw);
      dispatch({ type: "PATCH_PREFERENCES", patch });
    } catch (error) {
      if (!disposed) {
        dispatch({ type: "SET_ERROR", error: mailError(error) });
      }
    }
  }

  async function refresh(): Promise<void> {
    if (state.syncing || disposed) return;
    dispatch({ type: "SET_SYNCING", syncing: true });
    try {
      await ports.transport.refresh(effectiveAccountId());
      if (!disposed) await reloadEvents();
    } catch (error) {
      if (!disposed) {
        handleTransportError(error, "calendar.refreshFailed", {
          en: "Couldn't refresh the calendar.",
          ko: "캘린더를 새로고침하지 못했습니다.",
        });
      }
    } finally {
      dispatch({ type: "SET_SYNCING", syncing: false });
    }
  }

  function setSearchQuery(query: string): void {
    cancelSearchTimer();
    latestSearchQuery = query;
    dispatch({ type: "SEARCH_QUERY_CHANGED", query });

    if (query.trim().length === 0) return;

    cancelSearchTimer = ports.clock.after(timing.searchDebounceMs, () => {
      void (async () => {
        try {
          const raw = await ports.transport.searchCalendarEvents(effectiveAccountId(), query);
          if (disposed || latestSearchQuery !== query) return;
          const { events } = parseCalendarEventsResponse(raw);
          dispatch({ type: "SEARCH_RESULTS_RECEIVED", query, results: events });
        } catch (error) {
          if (disposed || latestSearchQuery !== query) return;
          const err = mailError(error);
          dispatch({ type: "SEARCH_FAILED", query, error: err });
          if (needsSignIn(err)) dispatch({ type: "SET_REAUTH_REQUIRED", reauthRequired: true });
          ports.effects.toast("error", "calendar.searchFailed", {
            en: "Couldn't search calendar events.",
            ko: "캘린더 일정을 검색하지 못했습니다.",
          });
        }
      })();
    });
  }

  function openSearchResult(event: CalendarEvent): void {
    const targetDate = event.all_day
      ? (parseAllDayDate(event.dtstart) ?? new Date(event.dtstart))
      : new Date(event.dtstart);
    dispatch({ type: "SET_DATE", date: targetDate });
    ports.effects.onSelectEvent?.(event);
    setSearchQuery("");
  }

  async function dropEvent(event: CalendarEvent, start: Date, end: Date, isAllDay: boolean): Promise<void> {
    const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
    if (isEventReadOnly(event, readOnlyIds)) return;

    await withInFlightGuard(`drop:${event.id}`, async () => {
      const timestamps = toServerTimestamps(
        start,
        end,
        isAllDay,
        state.preferences.selectedTimezone,
        ports.tz,
      );
      const idempotencyKey = ports.ids.nextId();

      if (state.altKeyPressed) {
        const payload: CreateCalendarEventInput = {
          account_id: event.account_id,
          summary: event.summary,
          description: event.description,
          dtstart: timestamps.dtstart,
          dtend: timestamps.dtend,
          location: event.location,
          all_day: isAllDay,
          color: event.color,
          time_zone: timestamps.time_zone,
          calendar_id: event.google_calendar_id,
          category: event.category,
          travel_time_minutes: event.travel_time_minutes,
          event_type: event.event_type,
          idempotency_key: idempotencyKey,
        };
        const outcome = await sendOrQueue(
          { kind: "create", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
          "calendar.eventUpdateFailed",
          { en: "Couldn't update the event.", ko: "일정을 수정하지 못했습니다." },
        );
        if (outcome === "sent") {
          ports.effects.toast("success", "calendar.grid.duplicatedByDrag");
          await reloadEvents();
        }
        return;
      }

      const resolved = await resolveScope(event, "edit");
      if (!resolved) return;

      const payload: UpdateCalendarEventInput = {
        event_id: event.id,
        summary: event.summary,
        description: event.description,
        location: event.location,
        dtstart: timestamps.dtstart,
        dtend: timestamps.dtend,
        all_day: isAllDay,
        time_zone: timestamps.time_zone,
        edit_scope: resolved.scope,
        idempotency_key: idempotencyKey,
      };
      const outcome = await sendOrQueue(
        { kind: "update", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
        "calendar.eventUpdateFailed",
        { en: "Couldn't update the event.", ko: "일정을 수정하지 못했습니다." },
      );
      if (outcome === "sent") {
        ports.effects.toast("success", "calendar.eventUpdated");
        await reloadEvents();
      }
    });
  }

  /**
   * Fixes Defect #2 (no stale closure), Defect #4 (preserves all-day `YYYY-MM-DD` format),
   * and Defect #5 (converts non-local timezone back to UTC).
   */
  async function resizeEvent(event: CalendarEvent, start: Date, end: Date): Promise<void> {
    const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
    if (isEventReadOnly(event, readOnlyIds)) return;

    await withInFlightGuard(`resize:${event.id}`, async () => {
      const resolved = await resolveScope(event, "edit");
      if (!resolved) return;

      const timestamps = toServerTimestamps(
        start,
        end,
        event.all_day,
        state.preferences.selectedTimezone,
        ports.tz,
      );
      const idempotencyKey = ports.ids.nextId();
      const payload: UpdateCalendarEventInput = {
        event_id: event.id,
        summary: event.summary,
        description: event.description,
        location: event.location,
        dtstart: timestamps.dtstart,
        dtend: timestamps.dtend,
        all_day: event.all_day,
        time_zone: timestamps.time_zone,
        edit_scope: resolved.scope,
        idempotency_key: idempotencyKey,
      };
      const outcome = await sendOrQueue(
        { kind: "update", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
        "calendar.eventUpdateFailed",
        { en: "Couldn't update the event.", ko: "일정을 수정하지 못했습니다." },
      );
      if (outcome === "sent") {
        ports.effects.toast("success", "calendar.eventUpdated");
        await reloadEvents();
      }
    });
  }

  /**
   * Fixes Defect #6 (blocks read-only events) and Defect #7 (preserves description, location,
   * dtend, time_zone, and edit_scope when moving an event to another calendar).
   */
  async function changeEventCalendar(event: CalendarEvent, targetCalendarId: string): Promise<void> {
    const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
    if (isEventReadOnly(event, readOnlyIds)) return;

    await withInFlightGuard(`move:${event.id}`, async () => {
      const resolved = await resolveScope(event, "edit");
      if (!resolved) return;

      const idempotencyKey = ports.ids.nextId();
      const payload: UpdateCalendarEventInput = {
        event_id: event.id,
        summary: event.summary,
        description: event.description,
        location: event.location,
        dtstart: event.dtstart,
        dtend: event.dtend,
        all_day: event.all_day,
        time_zone: event.all_day ? undefined : (event.time_zone ?? state.preferences.selectedTimezone),
        edit_scope: resolved.scope,
        target_calendar_id: targetCalendarId,
        idempotency_key: idempotencyKey,
      };
      const outcome = await sendOrQueue(
        { kind: "update", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
        "calendar.moveFailed",
        { en: "Couldn't move the event.", ko: "일정을 이동하지 못했습니다." },
      );
      if (outcome === "sent") {
        ports.effects.toast("success", "calendar.eventUpdated");
        await reloadEvents();
      }
    });
  }

  /**
   * Fixes Defect #6 (filters out read-only events) and Defect #7 (preserves full event fields).
   */
  async function bulkChangeCalendar(targetCalendarId: string): Promise<void> {
    await withInFlightGuard("bulkMove", async () => {
      const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
      const { writable } = getWritableSelectedEvents(state.selectedEventIds, state.events, readOnlyIds);
      if (writable.length === 0) return;

      const results: Array<"sent" | "queued" | "failed"> = [];
      let cancelledAny = false;
      for (const event of writable) {
        const resolved = await resolveScope(event, "edit");
        if (!resolved) {
          cancelledAny = true;
          continue;
        }
        const idempotencyKey = ports.ids.nextId();
        const payload: UpdateCalendarEventInput = {
          event_id: event.id,
          summary: event.summary,
          description: event.description,
          location: event.location,
          dtstart: event.dtstart,
          dtend: event.dtend,
          all_day: event.all_day,
          time_zone: event.all_day ? undefined : (event.time_zone ?? state.preferences.selectedTimezone),
          edit_scope: resolved.scope,
          target_calendar_id: targetCalendarId,
          idempotency_key: idempotencyKey,
        };
        results.push(
          await sendOrQueue(
            { kind: "update", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
            "calendar.bulkMoveFailed",
            { en: "Couldn't move the selected events.", ko: "선택한 일정을 이동하지 못했습니다." },
          ),
        );
      }

      if (results.some((r) => r === "sent")) {
        ports.effects.toast("success", "calendar.eventsMoved");
        await reloadEvents();
      }
      if (results.length > 0 && !cancelledAny && results.every((r) => r !== "failed")) {
        dispatch({ type: "CLEAR_SELECTION" });
      }
    });
  }

  async function deleteEvent(event: CalendarEvent): Promise<void> {
    const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
    if (isEventReadOnly(event, readOnlyIds)) return;

    await withInFlightGuard(`delete:${event.id}`, async () => {
      const resolved = await resolveScope(event, "delete");
      if (!resolved) return;

      const idempotencyKey = ports.ids.nextId();
      const payload: DeleteCalendarEventInput = {
        event_id: event.id,
        account_id: event.account_id,
        edit_scope: resolved.scope,
        idempotency_key: idempotencyKey,
      };
      const outcome = await sendOrQueue(
        { kind: "delete", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
        "calendar.deleteFailed",
        { en: "Couldn't delete the event.", ko: "일정을 삭제하지 못했습니다." },
      );
      if (outcome === "sent") {
        ports.effects.toast("success", "calendar.eventDeleted");
        await reloadEvents();
      }
    });
  }

  /**
   * Fixes Defect #6: filters out read-only events before bulk deleting.
   */
  async function bulkDeleteSelected(): Promise<void> {
    await withInFlightGuard("bulkDelete", async () => {
      const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
      const { writable } = getWritableSelectedEvents(state.selectedEventIds, state.events, readOnlyIds);
      if (writable.length === 0) return;

      const results: Array<"sent" | "queued" | "failed"> = [];
      let cancelledAny = false;
      for (const event of writable) {
        const resolved = await resolveScope(event, "delete");
        if (!resolved) {
          cancelledAny = true;
          continue;
        }
        const idempotencyKey = ports.ids.nextId();
        const payload: DeleteCalendarEventInput = {
          event_id: event.id,
          account_id: event.account_id,
          edit_scope: resolved.scope,
          idempotency_key: idempotencyKey,
        };
        results.push(
          await sendOrQueue(
            { kind: "delete", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
            "calendar.bulkDeleteFailed",
            { en: "Couldn't delete the selected events.", ko: "선택한 일정을 삭제하지 못했습니다." },
          ),
        );
      }

      if (results.some((r) => r === "sent")) {
        ports.effects.toast("success", "calendar.eventsDeleted");
        await reloadEvents();
      }
      if (results.length > 0 && !cancelledAny && results.every((r) => r !== "failed")) {
        dispatch({ type: "CLEAR_SELECTION" });
      }
    });
  }

  async function duplicateEvent(event: CalendarEvent): Promise<void> {
    const readOnlyIds = buildReadOnlyCalendarIdSet(state.calendars);
    if (isEventReadOnly(event, readOnlyIds)) return;

    await withInFlightGuard(`duplicate:${event.id}`, async () => {
      const idempotencyKey = ports.ids.nextId();
      const payload: CreateCalendarEventInput = {
        account_id: event.account_id,
        summary: event.summary,
        description: event.description,
        dtstart: event.dtstart,
        dtend: event.dtend,
        location: event.location,
        all_day: event.all_day,
        color: event.color,
        time_zone: event.all_day ? undefined : (event.time_zone ?? state.preferences.selectedTimezone),
        calendar_id: event.google_calendar_id,
        category: event.category,
        travel_time_minutes: event.travel_time_minutes,
        event_type: event.event_type,
        idempotency_key: idempotencyKey,
      };
      const outcome = await sendOrQueue(
        { kind: "create", idempotencyKey, enqueuedAt: ports.clock.now(), attempts: 0, payload },
        "calendar.duplicateFailed",
        { en: "Couldn't duplicate the event.", ko: "일정을 복제하지 못했습니다." },
      );
      if (outcome === "sent") {
        ports.effects.toast("success", "calendar.eventDuplicated");
        await reloadEvents();
      }
    });
  }

  /**
   * Executes sequentially in `selectedEventIds` order (contract §14).
   * Fixes Defect #8: passes `ev.dtend ?? ev.dtstart` as the end bound and extracts individual
   * VEVENT blocks matching `ev.uid` instead of greedily slicing the whole ICS payload.
   *
   * CHECK: Confirm whether `exportCalendarIcs` treats `end` as exclusive or inclusive on the backend.
   */
  async function exportSelectedEventsIcs(): Promise<void> {
    await withInFlightGuard("bulkExportIcs", async () => {
      const byId = new Map(state.events.map((e) => [e.id, e] as const));
      const parts: string[] = [];

      try {
        for (const id of state.selectedEventIds) {
          const ev = byId.get(id);
          if (!ev) continue;
          const calendarIds = ev.google_calendar_id ? [ev.google_calendar_id] : undefined;
          const raw = await ports.transport.exportCalendarIcs(
            ev.account_id,
            calendarIds,
            ev.dtstart,
            ev.dtend ?? ev.dtstart,
          );
          const icsText = parseIcsResponse(raw);
          const extracted = extractVEvents(icsText, ev.uid);
          parts.push(...extracted);
        }
      } catch (error) {
        handleTransportError(error, "calendar.exportFailed", {
          en: "Couldn't export the selected events.",
          ko: "선택한 일정을 내보내지 못했습니다.",
        });
        return;
      }

      if (parts.length === 0) {
        ports.effects.toast("warning", "calendar.exportEmpty");
        return;
      }

      const combined = buildCombinedIcs(parts);
      await ports.effects.exportIcsFile("exported_events.ics", combined);
      ports.effects.toast("success", "calendar.exportSuccess");
      dispatch({ type: "CLEAR_SELECTION" });
    });
  }

  async function openInGoogleCalendar(event: CalendarEvent): Promise<void> {
    const url = buildGoogleCalendarUrl(event.uid, event.google_calendar_id);
    await ports.effects.openExternal(url);
  }

  async function toggleCalendar(calendar: CalendarInfo): Promise<void> {
    await withInFlightGuard(`toggleCal:${calendar.id}`, async () => {
      try {
        await ports.transport.toggleCalendar(calendar);
        if (disposed) return;
        const nextCalendars = state.calendars.map((c) =>
          c.id === calendar.id ? { ...c, active: !c.active } : c,
        );
        dispatch({ type: "SET_CALENDARS", calendars: nextCalendars });
        await reloadEvents();
      } catch (error) {
        handleTransportError(error, "calendar.toggleFailed", {
          en: "Couldn't update calendar visibility.",
          ko: "캘린더 표시 설정을 변경하지 못했습니다.",
        });
      }
    });
  }

  async function submitQuickAdd(): Promise<void> {
    const text = state.quickAdd.text.trim();
    if (!text || !ports.transport.quickAdd) return;
    await withInFlightGuard("quickAdd", async () => {
      try {
        await ports.transport.quickAdd?.(effectiveAccountId(), text);
        if (disposed) return;
        dispatch({ type: "QUICK_ADD_TEXT_CHANGED", text: "" });
        dispatch({ type: "QUICK_ADD_PREVIEW_CHANGED", preview: null });
        await reloadEvents();
      } catch (error) {
        handleTransportError(error, "calendar.quickAddFailed", {
          en: "Couldn't add the event.",
          ko: "일정을 추가하지 못했습니다.",
        });
      }
    });
  }

  async function handleSyncEvent(
    kind: "calendar-events-changed" | "calendar-preferences-changed",
    detail?: unknown,
  ): Promise<void> {
    if (kind === "calendar-events-changed") {
      if (typeof detail === "string" && detail !== effectiveAccountId()) return;
      await reloadEvents();
      return;
    }
    await Promise.all([loadPreferences(), reloadEvents()]);
  }

  function handleMailEvent(event: MailEvent): void {
    const accId = effectiveAccountId();
    if (event.kind === "authRequired" && (!accId || event.accountId === accId)) {
      dispatch({ type: "SET_REAUTH_REQUIRED", reauthRequired: true });
    } else if (event.kind === "authRefreshSucceeded" && (!accId || event.accountId === accId)) {
      dispatch({ type: "SET_REAUTH_REQUIRED", reauthRequired: false });
    } else if (event.kind === "connection" && (!accId || event.accountId === accId)) {
      setOnline(event.connected);
    }
  }

  async function flushOfflineQueue(): Promise<void> {
    if (flushingQueue || disposed || !state.isOnline || state.offlineQueue.length === 0) return;
    flushingQueue = true;
    cancelQueueTimer();
    let flushedAny = false;

    try {
      while (!disposed && state.isOnline && state.offlineQueue.length > 0) {
        const head = state.offlineQueue[0];
        if (!head) break;
        try {
          await executeMutationNow(head);
          dispatch({ type: "DEQUEUE_OFFLINE_MUTATION", idempotencyKey: head.idempotencyKey });
          flushedAny = true;
        } catch (error) {
          if (!isRetryableError(error) || head.attempts + 1 >= timing.queueMaxAttempts) {
            dispatch({ type: "DEQUEUE_OFFLINE_MUTATION", idempotencyKey: head.idempotencyKey });
            handleTransportError(error, "calendar.offlineMutationFailed", {
              en: "Couldn't sync an offline calendar change.",
              ko: "오프라인 캘린더 변경 사항을 동기화하지 못했습니다.",
            });
            continue;
          }

          dispatch({ type: "INCREMENT_OFFLINE_ATTEMPT", idempotencyKey: head.idempotencyKey });
          const delay = Math.min(
            timing.queueRetryBaseMs * 2 ** head.attempts,
            timing.queueRetryMaxMs,
          );
          cancelQueueTimer = ports.clock.after(delay, () => {
            void flushOfflineQueue();
          });
          break;
        }
      }
    } finally {
      flushingQueue = false;
    }

    if (flushedAny && !disposed) {
      await reloadEvents();
    }
  }

  function setOnline(online: boolean): void {
    const wasOnline = state.isOnline;
    dispatch({ type: "SET_ONLINE", isOnline: online });
    if (online && !wasOnline) {
      void flushOfflineQueue();
    }
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    dispatch,
    reloadEvents,
    loadPreferences,
    refresh,
    setSearchQuery,
    openSearchResult,
    dropEvent,
    resizeEvent,
    changeEventCalendar,
    bulkChangeCalendar,
    deleteEvent,
    bulkDeleteSelected,
    duplicateEvent,
    exportSelectedEventsIcs,
    openInGoogleCalendar,
    toggleCalendar,
    submitQuickAdd,
    handleSyncEvent,
    handleMailEvent,
    setOnline,
    flushOfflineQueue,
    dispose() {
      disposed = true;
      cancelSearchTimer();
      cancelQueueTimer();
      listeners.clear();
    },
  };
}
