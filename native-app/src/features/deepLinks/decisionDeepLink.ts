import type { TimerHandle, TimerScheduler } from "../shared/clock";

export const DECISION_FOCUS_TTL_MS = 10_000;
export const NATIVE_OPEN_URL_EVENT = "ferryx:native-open-url";
export const NATIVE_PENDING_OPEN_URLS_KEY = "__ferryxPendingOpenUrls";

export type DeepLinkPanel = "decision" | "session";

export type ParsedDeepLink =
  | {
      readonly panel: DeepLinkPanel;
      readonly sessionRef: string | null;
    }
  | {
      readonly panel: "chat";
      readonly sessionRef: null;
      readonly threadId: string;
    };

export type DecisionFocus =
  | {
      readonly panel: DeepLinkPanel;
      readonly sessionRef: string | null;
      readonly seq: number;
    }
  | {
      readonly panel: "chat";
      readonly sessionRef: null;
      readonly threadId: string;
      readonly seq: number;
    };

export type DeepLinkSource = "initial" | "pending_queue" | "bridge_poll" | "live";

/**
 * External mail-link detector (source not shown in contract).
 * Returning true claims the URL so panel deep-link focus ignores it.
 */
export interface MailLinkHandler {
  captureMailLink(url: string): boolean;
}

/**
 * Native/host transport for Expo Linking / push notification deep links.
 * Replaces web window events, window.__ferryxPendingOpenUrls, and Tauri IPC.
 */
export interface DeepLinkTransport {
  subscribe(listener: (url: unknown) => void): () => void;
  drainPendingUrls(): readonly unknown[];
  takePendingNotificationUrl(): Promise<string | null>;
}

/**
 * Optional renderer probe for requireRendered card consumption (replaces DOM querySelectorAll).
 */
export interface RenderedCardProbe {
  isSessionRefRendered(sessionRef: string): boolean;
}

export interface DecisionFocusState {
  readonly focus: DecisionFocus | null;
  readonly armed: boolean;
  readonly nextSeq: number;
  readonly followedUrls: ReadonlySet<string>;
}

export type DecisionFocusAction =
  | {
      readonly type: "RECEIVE_URL";
      readonly rawUrl: unknown;
      readonly origin: string;
      readonly source: DeepLinkSource;
      readonly mailLinkHandler?: MailLinkHandler;
    }
  | {
      readonly type: "SET_ARMED";
      readonly armed: boolean;
    }
  | {
      readonly type: "ACKNOWLEDGE";
      readonly seq: number;
    }
  | {
      readonly type: "EXPIRE";
      readonly seq: number;
    };

export interface DecisionFocusTransition {
  readonly state: DecisionFocusState;
  readonly linked: DecisionFocus | null;
  readonly expired: DecisionFocus | null;
}

function isControlOrBidiCodePoint(code: number): boolean {
  if (code < 0x20 || (code >= 0x7f && code <= 0x9f)) {
    return true;
  }
  if (code === 0x200e || code === 0x200f) {
    return true;
  }
  if (code >= 0x202a && code <= 0x202e) {
    return true;
  }
  if (code >= 0x2066 && code <= 0x2069) {
    return true;
  }
  return false;
}

/**
 * Validates thread IDs and pane session/message segments.
 * Allows Unicode (including Hangul); rejects empty strings, leading/trailing whitespace,
 * ASCII/C1 control chars, and Unicode bidi control chars.
 */
export function isThreadId(value: string): boolean {
  if (value.length === 0 || value.trim() !== value) {
    return false;
  }
  for (const ch of value) {
    const code = ch.codePointAt(0);
    if (code === undefined || isControlOrBidiCodePoint(code)) {
      return false;
    }
  }
  return true;
}

/**
 * Validates `<hostId>:<backendSessionId>` with both halves non-empty and free of
 * whitespace, control characters, and Unicode bidi controls.
 */
export function isSessionRef(value: string): boolean {
  if (value.length === 0 || value.trim() !== value) {
    return false;
  }
  const colon = value.indexOf(":");
  if (colon <= 0 || colon >= value.length - 1) {
    return false;
  }
  const hostId = value.slice(0, colon);
  const backendSessionId = value.slice(colon + 1);
  if (hostId.trim() !== hostId || backendSessionId.trim() !== backendSessionId) {
    return false;
  }
  // CHECK: Contract notes isSessionRef should not allow whitespace/control/bidi chars.
  // Rejecting any internal whitespace in addition to leading/trailing whitespace; confirm
  // if backendSessionId can ever legitimately contain spaces.
  for (const ch of value) {
    const code = ch.codePointAt(0);
    if (code === undefined || isControlOrBidiCodePoint(code) || /\s/.test(ch)) {
      return false;
    }
  }
  return true;
}

function parseLegacySupervisorHash(hash: string): ParsedDeepLink | undefined {
  if (hash !== "#/supervisor" && !hash.startsWith("#/supervisor?")) {
    return undefined;
  }
  const query = hash.startsWith("#/supervisor?") ? hash.slice("#/supervisor?".length) : "";
  const params = new URLSearchParams(query);
  const session = params.get("session");
  return {
    panel: "decision",
    sessionRef: session !== null && isSessionRef(session) ? session : null,
  };
}

/**
 * Parses a deep link URL against the expected app origin.
 *
 * CHECK: Native Expo deep links often use a custom scheme (e.g. `ferryx://...`) rather than
 * an HTTP(S) origin. `new URL(raw, origin)` with `url.origin !== origin` follows the web
 * contract strictly; verify whether Expo custom-scheme URLs should be normalized before parsing.
 */
export function parseDecisionDeepLink(raw: string, origin: string): ParsedDeepLink | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }

  if (url.origin !== origin) {
    return null;
  }

  const panel = url.searchParams.get("panel");
  if (panel === "decision" || panel === "session") {
    const session = url.searchParams.get("session");
    return {
      panel,
      sessionRef: session !== null && isSessionRef(session) ? session : null,
    };
  }

  if (panel === "chat") {
    const threadId = url.searchParams.get("thread");
    if (threadId !== null) {
      return isThreadId(threadId)
        ? { panel: "chat", sessionRef: null, threadId }
        : null;
    }

    const session = url.searchParams.get("session");
    const message = url.searchParams.get("message");
    if (session === null || !isThreadId(session)) {
      return null;
    }
    // CHECK: Contract defect states empty `message=` must not collapse to `pane:<session>/`.
    // When `message` is omitted (`null`), this allows `pane:<session>/`; confirm whether
    // `message` should be strictly required (non-null and non-empty) on pane chat links.
    if (message !== null && !isThreadId(message)) {
      return null;
    }
    const normalized = `pane:${session}/${message ?? ""}`;
    return isThreadId(normalized)
      ? { panel: "chat", sessionRef: null, threadId: normalized }
      : null;
  }

  const legacy = parseLegacySupervisorHash(url.hash);
  if (legacy !== undefined) {
    return legacy;
  }

  return null;
}

/**
 * Pure URL cleanup helper (strips deep-link query params and legacy `#/supervisor` hash).
 *
 * CHECK: Native Expo apps do not use `window.history.replaceState`; callers can use this
 * when synchronizing a router path or web fallback.
 */
export function stripDecisionDeepLinkParams(raw: string, origin: string): string | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }
  if (url.origin !== origin) {
    return null;
  }

  const panel = url.searchParams.get("panel");
  const isChat = panel === "chat";
  url.searchParams.delete("panel");
  url.searchParams.delete("session");
  if (isChat) {
    url.searchParams.delete("thread");
    url.searchParams.delete("message");
  }

  const keptHash =
    url.hash === "#/supervisor" || url.hash.startsWith("#/supervisor?") ? "" : url.hash;
  const search = url.searchParams.toString();
  return `${url.pathname}${search.length > 0 ? `?${search}` : ""}${keptHash}`;
}

export function createInitialDecisionFocusState(armed = false): DecisionFocusState {
  return {
    focus: null,
    armed,
    nextSeq: 1,
    followedUrls: new Set<string>(),
  };
}

/**
 * Pure state reducer for deep-link focus lifecycle.
 */
export function reduceDecisionFocus(
  state: DecisionFocusState,
  action: DecisionFocusAction,
): DecisionFocusTransition {
  switch (action.type) {
    case "RECEIVE_URL": {
      if (typeof action.rawUrl !== "string") {
        return { state, linked: null, expired: null };
      }
      if (action.mailLinkHandler?.captureMailLink(action.rawUrl)) {
        return { state, linked: null, expired: null };
      }
      if (action.source === "bridge_poll" && state.followedUrls.has(action.rawUrl)) {
        return { state, linked: null, expired: null };
      }

      const parsed = parseDecisionDeepLink(action.rawUrl, action.origin);
      if (parsed === null) {
        return { state, linked: null, expired: null };
      }

      const followedUrls = new Set(state.followedUrls);
      followedUrls.add(action.rawUrl);

      const seq = state.nextSeq;
      const focus: DecisionFocus =
        parsed.panel === "chat"
          ? {
              panel: "chat",
              sessionRef: null,
              threadId: parsed.threadId,
              seq,
            }
          : {
              panel: parsed.panel,
              sessionRef: parsed.sessionRef,
              seq,
            };

      return {
        state: {
          ...state,
          focus,
          nextSeq: seq + 1,
          followedUrls,
        },
        linked: focus,
        expired: null,
      };
    }

    case "SET_ARMED": {
      if (state.armed === action.armed) {
        return { state, linked: null, expired: null };
      }
      return {
        state: { ...state, armed: action.armed },
        linked: null,
        expired: null,
      };
    }

    case "ACKNOWLEDGE": {
      if (state.focus === null || state.focus.seq !== action.seq) {
        return { state, linked: null, expired: null };
      }
      return {
        state: { ...state, focus: null },
        linked: null,
        expired: null,
      };
    }

    case "EXPIRE": {
      if (!state.armed || state.focus === null || state.focus.seq !== action.seq) {
        return { state, linked: null, expired: null };
      }
      return {
        state: { ...state, focus: null },
        linked: null,
        expired: state.focus,
      };
    }
  }
}

/**
 * Resolves the target sessionRef for a specific non-chat panel (`decision` or `session`).
 * Enforces panel matching so a `decision` panel cannot consume a `session` panel's focus.
 */
export function decisionForFocus(
  focus: DecisionFocus | null,
  expectedPanel: DeepLinkPanel,
  cardRefs: readonly string[],
): string | null {
  if (focus === null || focus.panel !== expectedPanel || focus.sessionRef === null) {
    return null;
  }
  return cardRefs.includes(focus.sessionRef) ? focus.sessionRef : null;
}

/**
 * Returns true when focus targets a non-chat panel with no specific session card.
 */
export function isPanelOnlyFocus(
  focus: DecisionFocus | null,
  expectedPanel: DeepLinkPanel,
): boolean {
  return focus !== null && focus.panel === expectedPanel && focus.sessionRef === null;
}

/**
 * Promotes the row matching `focusedRef` to index 0 while preserving relative order of all others.
 */
export function withFocusedRowFirst<T>(
  rows: readonly T[],
  focusedRef: string | null,
  getRef: (row: T) => string,
): T[] {
  if (focusedRef === null) {
    return [...rows];
  }
  const at = rows.findIndex((row) => getRef(row) === focusedRef);
  if (at <= 0) {
    return [...rows];
  }
  const target = rows[at];
  if (target === undefined) {
    return [...rows];
  }
  return [target, ...rows.slice(0, at), ...rows.slice(at + 1)];
}

export interface DecisionDeepLinkControllerOptions {
  readonly origin: string;
  readonly scheduler: TimerScheduler;
  readonly transport: DeepLinkTransport;
  readonly mailLinkHandler?: MailLinkHandler;
  readonly initialUrl?: string | null;
  readonly initialArmed?: boolean;
  readonly ttlMs?: number;
  readonly onLink?: (focus: DecisionFocus) => void;
  readonly onExpire?: (focus: DecisionFocus) => void;
  readonly onChange?: (state: DecisionFocusState) => void;
  readonly onBridgeError?: (error: unknown) => void;
}

export interface ConsumeCardFocusOptions {
  readonly panel: DeepLinkPanel;
  readonly target: string;
  readonly latestCardRefs: readonly string[];
  readonly requireRendered?: boolean;
  readonly renderedProbe?: RenderedCardProbe;
}

export interface DecisionDeepLinkController {
  start(): void;
  dispose(): void;
  getState(): DecisionFocusState;
  setArmed(armed: boolean): void;
  acknowledge(seq: number): void;
  acknowledgePanelOnly(panel: DeepLinkPanel): boolean;
  tryConsumeCardFocus(options: ConsumeCardFocusOptions): boolean;
}

/**
 * Imperative controller coordinating native deep-link ordering, deduplication, and TTL expiry.
 */
export function createDecisionDeepLinkController(
  options: DecisionDeepLinkControllerOptions,
): DecisionDeepLinkController {
  const ttlMs = options.ttlMs ?? DECISION_FOCUS_TTL_MS;
  let state = createInitialDecisionFocusState(options.initialArmed ?? false);
  let expiryTimer: TimerHandle | null = null;
  let unsubscribeTransport: (() => void) | null = null;
  let started = false;
  let disposed = false;

  const clearExpiryTimer = (): void => {
    if (expiryTimer !== null) {
      options.scheduler.clearTimeout(expiryTimer);
      expiryTimer = null;
    }
  };

  const syncExpiryTimer = (): void => {
    clearExpiryTimer();
    const currentFocus = state.focus;
    if (disposed || !state.armed || currentFocus === null) {
      return;
    }
    const seq = currentFocus.seq;
    expiryTimer = options.scheduler.setTimeout(() => {
      expiryTimer = null;
      dispatch({ type: "EXPIRE", seq });
    }, ttlMs);
  };

  const dispatch = (action: DecisionFocusAction): DecisionFocusTransition => {
    const prevState = state;
    const prevFocus = state.focus;
    const prevArmed = state.armed;
    const transition = reduceDecisionFocus(state, action);
    state = transition.state;

    if (prevFocus !== state.focus || prevArmed !== state.armed) {
      syncExpiryTimer();
    }
    if (transition.linked !== null) {
      options.onLink?.(transition.linked);
    }
    if (transition.expired !== null) {
      options.onExpire?.(transition.expired);
    }
    if (state !== prevState) {
      options.onChange?.(state);
    }
    return transition;
  };

  const follow = (rawUrl: unknown, source: DeepLinkSource): void => {
    if (disposed) {
      return;
    }
    dispatch({
      type: "RECEIVE_URL",
      rawUrl,
      origin: options.origin,
      source,
      mailLinkHandler: options.mailLinkHandler,
    });
  };

  return {
    start(): void {
      if (started || disposed) {
        return;
      }
      started = true;

      // Ordering rule: register live listener BEFORE draining pending queue or polling bridge.
      unsubscribeTransport = options.transport.subscribe((url) => {
        follow(url, "live");
      });

      if (options.initialUrl !== undefined && options.initialUrl !== null) {
        follow(options.initialUrl, "initial");
      }

      for (const pendingUrl of options.transport.drainPendingUrls()) {
        follow(pendingUrl, "pending_queue");
      }

      void options.transport.takePendingNotificationUrl().then(
        (url) => {
          if (url !== null) {
            follow(url, "bridge_poll");
          }
        },
        (error: unknown) => {
          // Do not silently swallow bridge errors.
          if (!disposed) {
            options.onBridgeError?.(error);
          }
        },
      );
    },

    dispose(): void {
      if (disposed) {
        return;
      }
      disposed = true;
      clearExpiryTimer();
      unsubscribeTransport?.();
      unsubscribeTransport = null;
    },

    getState(): DecisionFocusState {
      return state;
    },

    setArmed(armed: boolean): void {
      if (disposed) {
        return;
      }
      dispatch({ type: "SET_ARMED", armed });
    },

    acknowledge(seq: number): void {
      if (disposed) {
        return;
      }
      dispatch({ type: "ACKNOWLEDGE", seq });
    },

    acknowledgePanelOnly(panel: DeepLinkPanel): boolean {
      if (disposed || !isPanelOnlyFocus(state.focus, panel) || state.focus === null) {
        return false;
      }
      dispatch({ type: "ACKNOWLEDGE", seq: state.focus.seq });
      return true;
    },

    tryConsumeCardFocus(consumeOptions: ConsumeCardFocusOptions): boolean {
      if (disposed) {
        return false;
      }
      const current = state.focus;
      if (
        current === null ||
        current.panel !== consumeOptions.panel ||
        current.sessionRef !== consumeOptions.target
      ) {
        return false;
      }
      if (!consumeOptions.latestCardRefs.includes(consumeOptions.target)) {
        return false;
      }
      if (
        consumeOptions.requireRendered &&
        !consumeOptions.renderedProbe?.isSessionRefRendered(consumeOptions.target)
      ) {
        return false;
      }
      dispatch({ type: "ACKNOWLEDGE", seq: current.seq });
      return true;
    },
  };
}
