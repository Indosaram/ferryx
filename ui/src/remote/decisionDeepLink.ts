// Decision, session and supervisor chat deep links. A decision push opens
// `/?panel=decision&session=<sessionRef>`, a finished/error push `/?panel=session&session=<sessionRef>`
// and a supervisor chat reply `/?panel=chat&thread=<threadId>` (see ferryx-hub
// supervisor::push_policy::{decision_deep_link, session_deep_link, supervisor_chat_deep_link} and the
// APNs payload, which carries the same link). The native iOS/Android shell forwards a tapped
// notification as a `ferryx:native-open-url` window event (and queues cold-launch links in
// `window.__ferryxPendingOpenUrls`). All of them land here: the link becomes one `DecisionFocus`
// that navigation consumes exactly once, after the exact row is on screen.
//
// Wrong-session routing is the failure this module exists to prevent:
//  - a link that is not for this origin, not a decision/session panel, or malformed never routes;
//  - a `session` that is not a `<hostId>:<backendSessionId>` ref opens the panel alone, it never
//    guesses a card; a chat link without a thread is not a link;
//  - the newest link wins, and a focus no card claims is dropped after a while, so a card that
//    appears later does not steal focus from where the person has since gone;
//  - the link is stripped from the address bar once read, so a reload does not replay it.
// Notifications delivered before the canonical links shipped carry `/#/supervisor?session=<ref>`;
// that legacy form is still read during a rolling upgrade.
import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";

import type { DeepLinkPanel } from "../lib/scopedContracts";
import { captureMailLink } from "../mail/app/scheduled_link";

/** Where the panel focuses: one card, or just the panel when no valid session is named. */
export type DecisionFocus = {
  /** `<hostId>:<backendSessionId>`, or null for "open the panel". */
  readonly sessionRef: string | null;
  /** Bumps per link, so the same card tapped twice focuses twice. */
  readonly seq: number;
  /** Which panel the link opens; absent means `decision`. */
  readonly panel?: DeepLinkPanel | "chat";
  /** The supervisor chat thread a `chat` link opens. */
  readonly threadId?: string;
};

const paneLink = (session: string, message: string | null) => `pane:${session}/${message ?? ""}`;

/** `/?panel=chat&thread=<threadId>` (push_policy::supervisor_chat_deep_link): the chat panel on
 * that thread. The thread id is opaque; it is only compared, never parsed. */
export type ChatLinkTarget = { readonly sessionRef: null; readonly panel: "chat"; readonly threadId: string };

export type DecisionLinkTarget = { readonly sessionRef: string | null; readonly panel?: DeepLinkPanel } | ChatLinkTarget;

function focusFor(target: DecisionLinkTarget, seq: number): DecisionFocus {
  return target.panel === "chat"
    ? { sessionRef: null, seq, panel: "chat", threadId: target.threadId }
    : { sessionRef: target.sessionRef, seq, panel: target.panel };
}

/** The window event the native shell dispatches for a tapped notification (`detail.url`). */
export const NATIVE_OPEN_URL_EVENT = "ferryx:native-open-url";
/** Where the native shell queues links tapped before the page listened (cold launch). */
export const NATIVE_PENDING_OPEN_URLS_KEY = "__ferryxPendingOpenUrls";
/** How long an unclaimed focus stays before it is dropped. */
export const DECISION_FOCUS_TTL_MS = 10_000;

/** `<hostId>:<backendSessionId>`; both halves non-empty (the host id never holds `:`). */
export function isSessionRef(value: string): boolean {
  const colon = value.indexOf(":");
  return colon > 0 && colon < value.length - 1;
}

/** The backend session id inside a session ref (everything after the first `:`). */
export function backendSessionId(sessionRef: string): string | null {
  return isSessionRef(sessionRef) ? sessionRef.slice(sessionRef.indexOf(":") + 1) : null;
}

/** Reads a decision, session or chat deep link (or the legacy `/#/supervisor?session=` form). Null
 * for anything that is not one for `origin`. */
export function parseDecisionLink(raw: string, origin: string = window.location.origin): DecisionLinkTarget | null {
  let url: URL;
  try {
    url = new URL(raw, origin);
  } catch {
    return null;
  }
  if (url.origin !== origin) return null;
  const panel = url.searchParams.get("panel");
  if (panel === "chat") {
    const session = url.searchParams.get("session");
    // A pane session's message (push_policy `/?panel=chat&session=&message=`) travels as the thread
    // the surface is asked to show.
    if (session !== null) {
      const message = url.searchParams.get("message");
      const valid = session !== "" && isThreadId(session) && (message === null || isThreadId(message));
      return valid ? { sessionRef: null, panel: "chat", threadId: paneLink(session, message) } : null;
    }
    const threadId = url.searchParams.get("thread");
    return threadId && isThreadId(threadId) ? { sessionRef: null, panel: "chat", threadId } : null;
  }
  if (panel === "decision" || panel === "session") {
    const session = url.searchParams.get("session");
    return { sessionRef: session !== null && isSessionRef(session) ? session : null, panel };
  }
  const legacy = legacySupervisorSession(url.hash);
  if (legacy === undefined) return null;
  return { sessionRef: legacy !== null && isSessionRef(legacy) ? legacy : null, panel: "decision" };
}

/** The `session` of a legacy `#/supervisor?session=` hash: undefined when the hash is not that
 * route, null when it names no session. */
function legacySupervisorSession(hash: string): string | null | undefined {
  if (hash !== "#/supervisor" && !hash.startsWith("#/supervisor?")) return undefined;
  const query = hash.indexOf("?");
  return query < 0 ? null : new URLSearchParams(hash.slice(query + 1)).get("session");
}

/** A thread id as the hub mints it: no surrounding whitespace, no control or bidi characters. */
function isThreadId(value: string): boolean {
  if (value.trim() !== value) return false;
  for (const char of value) {
    const code = char.codePointAt(0) ?? 0;
    const control = code < 0x20 || (code >= 0x7f && code <= 0x9f);
    const bidi = code === 0x200e || code === 0x200f || (code >= 0x202a && code <= 0x202e) || (code >= 0x2066 && code <= 0x2069);
    if (control || bidi) return false;
  }
  return true;
}

/** `search` without the deep-link parameters, other parameters kept. */
export function withoutDecisionParams(search: string): string {
  const params = new URLSearchParams(search);
  if (params.get("panel") === "chat") {
    params.delete("thread");
    params.delete("message");
  }
  params.delete("panel");
  params.delete("session");
  const rest = params.toString();
  return rest ? `?${rest}` : "";
}

export type DecisionFocusApi = {
  readonly focus: DecisionFocus | null;
  /** The card for `focus` was found and shown: the focus is spent. */
  readonly acknowledge: (seq: number) => void;
};

export const DecisionFocusContext = createContext<DecisionFocusApi>({ focus: null, acknowledge: () => {} });

/** For the panel's decision cards: which card to bring into view, and how to say it was done. */
export function useDecisionFocus(): DecisionFocusApi {
  return useContext(DecisionFocusContext);
}

/**
 * Listens for decision deep links: the one this page was opened on, and the taps the native shell
 * forwards. `onLink` runs once per link with the fresh focus, after the hook has recorded it.
 */
export function useDecisionDeepLink(
  onLink?: (focus: DecisionFocus) => void,
  onExpire?: (focus: DecisionFocus) => void,
  /** The expiry clock runs only while armed (signed in), so a login in between does not eat the link. */
  armed = true,
): DecisionFocusApi {
  const seqRef = useRef(0);
  // Read without side effects: a strict-mode double render must see the same link twice.
  const [focus, setFocus] = useState<DecisionFocus | null>(() => {
    const target = parseDecisionLink(window.location.pathname + window.location.search + window.location.hash);
    if (!target) return null;
    seqRef.current = 1;
    return focusFor(target, 1);
  });
  const onLinkRef = useRef(onLink);
  onLinkRef.current = onLink;
  const onExpireRef = useRef(onExpire);
  onExpireRef.current = onExpire;

  // Strip the link from the address bar once read, so a reload does not replay it.
  useEffect(() => {
    const { pathname, search, hash } = window.location;
    if (!parseDecisionLink(pathname + search + hash)) return;
    const keptHash = legacySupervisorSession(hash) === undefined ? hash : "";
    window.history.replaceState(window.history.state, "", pathname + withoutDecisionParams(search) + keptHash);
  }, []);

  useEffect(() => {
    const follow = (url: unknown) => {
      // A mail tap is taken by the mail view, not by the panels.
      if (typeof url !== "string" || captureMailLink(url)) return;
      const target = parseDecisionLink(url);
      if (!target) return;
      seqRef.current += 1;
      const next = focusFor(target, seqRef.current);
      setFocus(next);
      onLinkRef.current?.(next);
    };
    // Links followed during this mount, so the native slot's copy of one is not followed again.
    const followedUrls = new Set<unknown>();
    const followOnce = (url: unknown) => {
      followedUrls.add(url);
      follow(url);
    };
    const onNative = (event: Event) => followOnce((event as CustomEvent<{ url?: unknown } | null>).detail?.url);
    // Listen before draining the native cold-launch queue, so a link forwarded in between is
    // neither lost nor read twice.
    window.addEventListener(NATIVE_OPEN_URL_EVENT, onNative);
    const host = window as unknown as Record<string, unknown>;
    const pending = host[NATIVE_PENDING_OPEN_URLS_KEY];
    if (Array.isArray(pending)) {
      host[NATIVE_PENDING_OPEN_URLS_KEY] = [];
      for (const url of pending) followOnce(url);
    }
    // The native shell also keeps the cold-launch tap in its own slot (`PendingTapUrl`); drain it
    // once. The command takes the link, so a remount does not replay it. Skip a URL already
    // followed during this mount so one cold-launch tap is never followed twice.
    let cancelled = false;
    if ("__TAURI_INTERNALS__" in window) {
      void import("@tauri-apps/api/core")
        .then(({ invoke }) => invoke<string | null>("take_pending_notification_url"))
        .then((url) => {
          if (cancelled) return;
          if (followedUrls.has(url)) return;
          follow(url);
        })
        .catch(() => {});
    }
    return () => {
      cancelled = true;
      window.removeEventListener(NATIVE_OPEN_URL_EVENT, onNative);
    };
  }, []);

  // The link this page opened on is reported once, at mount. Mount-only on purpose: an effect
  // keyed on `focus` would also fire for the first warm link and report it a second time (the
  // event handler already reports every warm link itself).
  const reportedInitial = useRef(false);
  useEffect(() => {
    if (reportedInitial.current) return;
    reportedInitial.current = true;
    if (focus) onLinkRef.current?.(focus);
    // eslint-disable-next-line react-hooks/exhaustive-deps -- mount only, see above
  }, []);

  const acknowledge = useCallback((seq: number) => {
    setFocus((current) => (current && current.seq === seq ? null : current));
  }, []);

  // An unclaimed focus expires (and is reported once); only the focus it was armed for is dropped.
  useEffect(() => {
    if (!focus || !armed) return;
    const timer = setTimeout(() => {
      onExpireRef.current?.(focus);
      acknowledge(focus.seq);
    }, DECISION_FOCUS_TTL_MS);
    return () => clearTimeout(timer);
  }, [focus, acknowledge, armed]);

  return { focus, acknowledge };
}

/** The card a focus names: an exact `sessionRef` match among the cards on the panel, else null.
 * Never falls back to another card; a link that names no session returns null (panel only). */
export function decisionForFocus(focus: DecisionFocus | null, cardRefs: readonly string[]): string | null {
  if (!focus || focus.sessionRef === null) return null;
  return cardRefs.includes(focus.sessionRef) ? focus.sessionRef : null;
}

/** `rows` with the row a focus targets moved first: the targeted row bypasses hold ordering, so
 * the link lands on it even while the panel holds its order. Otherwise unchanged. */
export function withFocusedRowFirst<T extends { readonly sessionRef: string }>(rows: readonly T[], sessionRef: string | null): T[] {
  const at = sessionRef === null ? -1 : rows.findIndex((row) => row.sessionRef === sessionRef);
  if (at <= 0) return [...rows];
  return [rows[at], ...rows.slice(0, at), ...rows.slice(at + 1)];
}

/** Whether the row for `sessionRef` is in the DOM (`data-session-ref`), compared exactly. */
export function isSessionRefRendered(sessionRef: string, root: ParentNode = document): boolean {
  for (const element of Array.from(root.querySelectorAll("[data-session-ref]"))) {
    if (element.getAttribute("data-session-ref") === sessionRef) return true;
  }
  return false;
}

export type FocusedDecisionOptions = {
  /** Spend the focus only once a `[data-session-ref]` element for the target is rendered. */
  readonly requireRendered?: boolean;
  readonly root?: ParentNode;
};

/**
 * For the panel's decision list: the sessionRef of the card to bring into view, once its card is
 * on the panel. `done` spends the focus after the card was scrolled to and highlighted; it never
 * spends it while the card is gone from the list (or, with `requireRendered`, not in the DOM), and
 * says whether it did. A link that names no session is spent as soon as the panel shows.
 */
export function useFocusedDecision(
  cardRefs: readonly string[],
  options: FocusedDecisionOptions = {},
): { sessionRef: string; done: () => boolean } | null {
  const { focus, acknowledge } = useDecisionFocus();
  const target = decisionForFocus(focus, cardRefs);
  // A chat link names no card either, but it belongs to the chat panel: never spend it here.
  const panelOnly = focus !== null && focus.panel !== "chat" && focus.sessionRef === null;
  const seq = focus?.seq;
  const latestRefs = useRef(cardRefs);
  latestRefs.current = cardRefs;
  const { requireRendered = false, root } = options;
  useEffect(() => {
    if (panelOnly && seq !== undefined) acknowledge(seq);
  }, [panelOnly, seq, acknowledge]);
  if (!focus || target === null) return null;
  return {
    sessionRef: target,
    done: () => {
      if (!latestRefs.current.includes(target)) return false;
      if (requireRendered && !isSessionRefRendered(target, root)) return false;
      acknowledge(focus.seq);
      return true;
    },
  };
}
