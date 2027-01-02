import type { MailError } from "../mail/data/errors";
import { computeIsMobile, computeSidebarVisible, navigateDate } from "./logic";
import type {
  CalendarAccount,
  CalendarCategory,
  CalendarEvent,
  CalendarInfo,
  CalendarPreferences,
  CalendarState,
  CalendarView,
  NavigateAction,
  OfflineMutation,
  QuickAddPreview,
  WeekStart,
} from "./types";

export interface InitialCalendarStateOptions {
  readonly now: Date;
  readonly localTimezone: string;
  readonly weekStart?: WeekStart;
  readonly paneWidth?: number | null;
  readonly windowWidth?: number;
  readonly accountId?: string;
  readonly isOnline?: boolean;
}

export function createInitialCalendarState(options: InitialCalendarStateOptions): CalendarState {
  const paneWidth = options.paneWidth ?? null;
  const windowWidth = options.windowWidth ?? 1280;
  return {
    view: "month",
    date: new Date(options.now.getTime()),
    paneWidth,
    windowWidth,
    isMobile: options.paneWidth !== undefined || options.windowWidth !== undefined
      ? computeIsMobile(paneWidth, windowWidth)
      : false,
    sidebarVisible: computeSidebarVisible(paneWidth, windowWidth),
    loading: false,
    syncing: false,
    reauthRequired: false,
    accountId: options.accountId ?? "",
    accounts: [],
    calendars: [],
    categories: [],
    events: [],
    selectedEventIds: [],
    altKeyPressed: false,
    preferences: {
      weekStart: options.weekStart ?? 0,
      hideWeekends: false,
      selectedTimezone: options.localTimezone,
      workingHoursStart: "09:00",
      workingHoursEnd: "18:00",
    },
    search: {
      query: "",
      results: [],
      focused: false,
      searching: false,
      activeResultIndex: -1,
    },
    quickAdd: {
      text: "",
      preview: null,
    },
    inFlightActions: [],
    isOnline: options.isOnline ?? true,
    offlineQueue: [],
    lastError: null,
  };
}

export type CalendarAction =
  | { readonly type: "SET_VIEW"; readonly view: CalendarView }
  | { readonly type: "SET_DATE"; readonly date: Date }
  | { readonly type: "NAVIGATE"; readonly action: NavigateAction; readonly now: Date }
  | { readonly type: "SET_PANE_WIDTH"; readonly paneWidth: number | null }
  | { readonly type: "SET_WINDOW_WIDTH"; readonly windowWidth: number }
  | { readonly type: "SET_LOADING"; readonly loading: boolean }
  | { readonly type: "SET_SYNCING"; readonly syncing: boolean }
  | { readonly type: "SET_REAUTH_REQUIRED"; readonly reauthRequired: boolean }
  | { readonly type: "SET_ACCOUNT_ID"; readonly accountId: string }
  | { readonly type: "SET_ACCOUNTS"; readonly accounts: readonly CalendarAccount[] }
  | { readonly type: "SET_CALENDARS"; readonly calendars: readonly CalendarInfo[] }
  | { readonly type: "SET_CATEGORIES"; readonly categories: readonly CalendarCategory[] }
  | { readonly type: "SET_EVENTS"; readonly events: readonly CalendarEvent[] }
  | { readonly type: "SET_SELECTED_EVENTS"; readonly eventIds: readonly string[] }
  | { readonly type: "CLEAR_SELECTION" }
  | { readonly type: "SET_ALT_KEY"; readonly pressed: boolean }
  | { readonly type: "WINDOW_BLUR" }
  | { readonly type: "PATCH_PREFERENCES"; readonly patch: Partial<CalendarPreferences> }
  | { readonly type: "SET_TIMEZONE"; readonly timezone: string }
  | { readonly type: "SEARCH_QUERY_CHANGED"; readonly query: string }
  | { readonly type: "SEARCH_FOCUS_CHANGED"; readonly focused: boolean }
  | { readonly type: "SEARCH_RESULTS_RECEIVED"; readonly query: string; readonly results: readonly CalendarEvent[] }
  | { readonly type: "SEARCH_FAILED"; readonly query: string; readonly error: MailError }
  | { readonly type: "SEARCH_ACTIVE_INDEX_CHANGED"; readonly index: number }
  | { readonly type: "SEARCH_CLEARED" }
  | { readonly type: "QUICK_ADD_TEXT_CHANGED"; readonly text: string }
  | { readonly type: "QUICK_ADD_PREVIEW_CHANGED"; readonly preview: QuickAddPreview | null }
  | { readonly type: "ACTION_STARTED"; readonly key: string }
  | { readonly type: "ACTION_FINISHED"; readonly key: string }
  | { readonly type: "SET_ONLINE"; readonly isOnline: boolean }
  | { readonly type: "ENQUEUE_OFFLINE_MUTATION"; readonly mutation: OfflineMutation }
  | { readonly type: "DEQUEUE_OFFLINE_MUTATION"; readonly idempotencyKey: string }
  | { readonly type: "INCREMENT_OFFLINE_ATTEMPT"; readonly idempotencyKey: string }
  | { readonly type: "SET_ERROR"; readonly error: MailError | null };

export function calendarReducer(state: CalendarState, action: CalendarAction): CalendarState {
  switch (action.type) {
    case "SET_VIEW":
      return { ...state, view: action.view };

    case "SET_DATE":
      return { ...state, date: new Date(action.date.getTime()) };

    case "NAVIGATE":
      return {
        ...state,
        date: navigateDate(state.date, action.action, state.view, state.isMobile, action.now),
      };

    case "SET_PANE_WIDTH": {
      const isMobile = computeIsMobile(action.paneWidth, state.windowWidth);
      const sidebarVisible = computeSidebarVisible(action.paneWidth, state.windowWidth);
      return { ...state, paneWidth: action.paneWidth, isMobile, sidebarVisible };
    }

    case "SET_WINDOW_WIDTH": {
      const isMobile = computeIsMobile(state.paneWidth, action.windowWidth);
      const sidebarVisible = computeSidebarVisible(state.paneWidth, action.windowWidth);
      return { ...state, windowWidth: action.windowWidth, isMobile, sidebarVisible };
    }

    case "SET_LOADING":
      return { ...state, loading: action.loading };

    case "SET_SYNCING":
      return { ...state, syncing: action.syncing };

    case "SET_REAUTH_REQUIRED":
      return { ...state, reauthRequired: action.reauthRequired };

    case "SET_ACCOUNT_ID":
      return { ...state, accountId: action.accountId };

    case "SET_ACCOUNTS":
      return { ...state, accounts: action.accounts };

    case "SET_CALENDARS":
      return { ...state, calendars: action.calendars };

    case "SET_CATEGORIES":
      return { ...state, categories: action.categories };

    case "SET_EVENTS":
      return { ...state, events: action.events };

    case "SET_SELECTED_EVENTS":
      return { ...state, selectedEventIds: [...action.eventIds] };

    case "CLEAR_SELECTION":
      return state.selectedEventIds.length === 0 ? state : { ...state, selectedEventIds: [] };

    case "SET_ALT_KEY":
      return state.altKeyPressed === action.pressed ? state : { ...state, altKeyPressed: action.pressed };

    // Fixes Defect #10: reset stuck Alt key when window loses focus.
    case "WINDOW_BLUR":
      return state.altKeyPressed ? { ...state, altKeyPressed: false } : state;

    case "PATCH_PREFERENCES":
      return { ...state, preferences: { ...state.preferences, ...action.patch } };

    case "SET_TIMEZONE":
      return {
        ...state,
        preferences: { ...state.preferences, selectedTimezone: action.timezone },
      };

    case "SEARCH_QUERY_CHANGED": {
      const trimmed = action.query.trim();
      if (trimmed.length === 0) {
        return {
          ...state,
          search: {
            ...state.search,
            query: action.query,
            results: [],
            searching: false,
            activeResultIndex: -1,
          },
        };
      }
      return {
        ...state,
        search: {
          ...state.search,
          query: action.query,
          searching: true,
          activeResultIndex: -1,
        },
      };
    }

    case "SEARCH_FOCUS_CHANGED":
      return { ...state, search: { ...state.search, focused: action.focused } };

    case "SEARCH_RESULTS_RECEIVED": {
      // Race protection (contract §7): ignore stale search responses.
      if (state.search.query !== action.query) return state;
      return {
        ...state,
        search: {
          ...state.search,
          results: action.results,
          searching: false,
          activeResultIndex: -1,
        },
      };
    }

    case "SEARCH_FAILED": {
      if (state.search.query !== action.query) return state;
      return {
        ...state,
        lastError: action.error,
        search: {
          ...state.search,
          results: [],
          searching: false,
          activeResultIndex: -1,
        },
      };
    }

    case "SEARCH_ACTIVE_INDEX_CHANGED":
      return {
        ...state,
        search: { ...state.search, activeResultIndex: action.index },
      };

    case "SEARCH_CLEARED":
      return {
        ...state,
        search: {
          ...state.search,
          query: "",
          results: [],
          searching: false,
          activeResultIndex: -1,
        },
      };

    case "QUICK_ADD_TEXT_CHANGED":
      return { ...state, quickAdd: { ...state.quickAdd, text: action.text } };

    case "QUICK_ADD_PREVIEW_CHANGED":
      return { ...state, quickAdd: { ...state.quickAdd, preview: action.preview } };

    case "ACTION_STARTED":
      if (state.inFlightActions.includes(action.key)) return state;
      return { ...state, inFlightActions: [...state.inFlightActions, action.key] };

    case "ACTION_FINISHED":
      if (!state.inFlightActions.includes(action.key)) return state;
      return { ...state, inFlightActions: state.inFlightActions.filter((k) => k !== action.key) };

    case "SET_ONLINE":
      return state.isOnline === action.isOnline ? state : { ...state, isOnline: action.isOnline };

    case "ENQUEUE_OFFLINE_MUTATION": {
      // Idempotent enqueue: ignore duplicates with the same idempotencyKey.
      if (state.offlineQueue.some((m) => m.idempotencyKey === action.mutation.idempotencyKey)) {
        return state;
      }
      return { ...state, offlineQueue: [...state.offlineQueue, action.mutation] };
    }

    case "DEQUEUE_OFFLINE_MUTATION":
      return {
        ...state,
        offlineQueue: state.offlineQueue.filter((m) => m.idempotencyKey !== action.idempotencyKey),
      };

    case "INCREMENT_OFFLINE_ATTEMPT":
      return {
        ...state,
        offlineQueue: state.offlineQueue.map((m) =>
          m.idempotencyKey === action.idempotencyKey ? { ...m, attempts: m.attempts + 1 } : m,
        ),
      };

    case "SET_ERROR":
      return { ...state, lastError: action.error };
  }
}
