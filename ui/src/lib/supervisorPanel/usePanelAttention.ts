// The daemon's attention group per backend session, read from the same supervisor panel snapshot
// and `panel.session` frames the panel renders, so the sidebar, tabs and panel draw one judgment.
import { useCallback, useEffect, useReducer, useRef, useState } from "react";
import { toast } from "sonner";

import { tr } from "../../mail/app/i18n/language";
import { toastError } from "../toastError";
import { attentionBySessionIdOf, type AttentionBySessionId, type SessionAttention } from "./sessionAttention";
import { useSessionStatusSnapshot } from "../sessionStatusStore";
import type { FleetSession, PanelEvent, PanelSnapshot, SessionRef, UndoHandle } from "./contract";
import {
  commitReorder,
  freezeListMembership,
  orderedKeys,
  reconcileHoldOrder,
  type HoldItem,
  type HoldOrder,
  type RankBand,
} from "./holdOrder";
import {
  clearUnknownDraftRequest,
  dropTriageRequest,
  inboxAnswerRequest,
  nextSnoozeWakeMs,
  optimisticTriagePatch,
  parseSessionTriageUndo,
  pruneSettledTriageOverlay,
  REQUEST_CONFLICT,
  SESSION_TRIAGE_LABELS,
  sessionTriageRequest,
  undoSessionTriageRequest,
  withTriageOverlay,
  type AgentControlRequest,
  type MutationFailedEvent,
  type SessionTriageAction,
  type SessionTriageUndo,
  type TriageOverlay,
  type TriageOverlayEntry,
} from "./model";

export type PanelAttentionSource = {
  load?: () => Promise<PanelSnapshot>;
  subscribe?: (handler: (event: PanelEvent) => void) => Promise<() => void>;
};

const EMPTY: AttentionBySessionId = {};

function sameSessionAttention(a: SessionAttention | undefined, b: SessionAttention | undefined): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return (
    a.group === b.group &&
    a.episodeId === b.episodeId &&
    a.lastSeenAtMs === b.lastSeenAtMs &&
    a.completedAtMs === b.completedAtMs &&
    a.leaseExpiresAtMs === b.leaseExpiresAtMs &&
    a.stale === b.stale &&
    a.read === b.read &&
    a.failed === b.failed &&
    a.outcome === b.outcome &&
    a.kind === b.kind &&
    a.exited === b.exited &&
    a.pairedClock === b.pairedClock
  );
}

export function sameAttentionMap(prev: AttentionBySessionId, next: AttentionBySessionId): boolean {
  if (prev === next) return true;
  const prevKeys = Object.keys(prev);
  const nextKeys = Object.keys(next);
  if (prevKeys.length !== nextKeys.length) return false;
  for (const key of prevKeys) {
    if (!Object.prototype.hasOwnProperty.call(next, key)) return false;
    if (!sameSessionAttention(prev[key], next[key])) return false;
  }
  return true;
}

export function usePanelAttention(source: PanelAttentionSource = {}): AttentionBySessionId {
  const snapshot = useSessionStatusSnapshot(source);
  const previous = useRef<AttentionBySessionId>(EMPTY);
  const next = attentionBySessionIdOf(snapshot.sessions);
  if (!sameAttentionMap(previous.current, next)) previous.current = next;
  return previous.current;
}

/** The longest delay `setTimeout` honours; a longer one overflows and fires at once. */
const MAX_TIMEOUT_MS = 2_147_483_647;

/**
 * Wakes the panel when the earliest active session snooze ends: at most one `setTimeout`, pinned
 * to that moment, and no polling. A wake further out than `setTimeout` can reach is re-armed in
 * steps until it is due. Returns the clock the panel should judge attention with (the
 * caller's `nowMs`, or the wake moment once the timer fired), so the snoozed row is re-judged
 * through `effectiveAttentionGroup`; `onWake` asks the host for a resync.
 */
export function useSnoozeWake(
  sessions: readonly Pick<FleetSession, "snoozeUntilMs">[],
  nowMs: number,
  onWake?: () => void,
): number {
  const [wokeAtMs, setWokeAtMs] = useState(0);
  const effectiveNowMs = Math.max(nowMs, wokeAtMs);
  const wakeAtMs = nextSnoozeWakeMs(sessions, effectiveNowMs);
  const onWakeRef = useRef(onWake);
  onWakeRef.current = onWake;
  useEffect(() => {
    if (wakeAtMs === null) return;
    let timer: ReturnType<typeof setTimeout>;
    const arm = () => {
      timer = setTimeout(() => {
        if (Date.now() < wakeAtMs) {
          arm();
          return;
        }
        setWokeAtMs(wakeAtMs);
        onWakeRef.current?.();
      }, Math.min(MAX_TIMEOUT_MS, Math.max(0, wakeAtMs - Date.now())));
    };
    arm();
    return () => clearTimeout(timer);
  }, [wakeAtMs]);
  return effectiveNowMs;
}

export interface HoldHandlers {
  readonly onPointerEnter: (event: { pointerType: string }) => void;
  readonly onPointerLeave: (event: { pointerType: string }) => void;
  readonly onTouchStart: () => void;
  readonly onTouchEnd: () => void;
  readonly onTouchCancel: () => void;
}

export interface HeldRows<T> {
  /** The rows to render, top to bottom; while held, a row that left the data keeps its last view. */
  readonly rows: readonly T[];
  readonly held: boolean;
  readonly pendingUrgentCount: number;
  /** The deep-link target on the list, to scroll into view. */
  readonly revealKey: string | null;
  /** Spread on the list container: hover (desktop) or touch (phone) holds the list. */
  readonly holdHandlers: HoldHandlers;
  /** The manual "Sort by latest": re-sorts to the natural order now. */
  readonly sortByLatest: () => void;
}

/**
 * The panel's rows in hold order (`holdOrder.ts`). `rows` come in natural priority order; a row
 * never moves inside its band until the owner re-sorts, and while the pointer or a finger is on
 * the list neither order nor membership changes. `revealKey` (the `useFocusedDecision` target)
 * bypasses the hold so a tapped alert always has its row.
 */
export function useHeldRows<T>(
  rows: readonly T[],
  keyOf: (row: T) => string,
  bandOf: (row: T) => RankBand,
  options: { readonly revealKey?: string | null } = {},
): HeldRows<T> {
  const [held, setHeld] = useState(false);
  const [, rerender] = useReducer((tick: number) => tick + 1, 0);
  const items: HoldItem[] = rows.map((row) => ({ key: keyOf(row), band: bandOf(row) }));
  const itemsRef = useRef(items);
  itemsRef.current = items;
  const orderRef = useRef<HoldOrder | null>(null);
  // The panel opening is a deliberate action: the first render commits the natural order.
  const order = orderRef.current === null ? commitReorder(items) : reconcileHoldOrder(orderRef.current, items);
  orderRef.current = order;
  const lastViewRef = useRef(new Map<string, T>());
  for (const row of rows) lastViewRef.current.set(keyOf(row), row);
  const frozenRef = useRef<readonly string[]>([]);
  const byKey = new Map(items.map((item) => [item.key, item] as const));
  const live = orderedKeys(order).flatMap((key) => {
    const item = byKey.get(key);
    return item ? [item] : [];
  });
  if (!held) frozenRef.current = live.map((item) => item.key);
  const list = freezeListMembership({ frozen: frozenRef.current, live, revealKey: options.revealKey ?? null }, held);
  const shown = list.keys.flatMap((key) => {
    const row = lastViewRef.current.get(key);
    return row === undefined ? [] : [row];
  });
  if (!held) {
    const keep = new Set(list.keys);
    for (const key of [...lastViewRef.current.keys()]) if (!keep.has(key)) lastViewRef.current.delete(key);
  }

  const commit = useCallback(() => {
    orderRef.current = commitReorder(itemsRef.current);
    rerender();
  }, []);
  const hold = useCallback(() => setHeld(true), []);
  const release = useCallback(() => {
    orderRef.current = commitReorder(itemsRef.current);
    setHeld(false);
  }, []);
  const holdHandlers: HoldHandlers = {
    onPointerEnter: (event) => {
      if (event.pointerType !== "touch") hold();
    },
    onPointerLeave: (event) => {
      if (event.pointerType !== "touch") release();
    },
    onTouchStart: hold,
    onTouchEnd: release,
    onTouchCancel: release,
  };
  return { rows: shown, held, pendingUrgentCount: list.pendingUrgentCount, revealKey: list.revealKey, holdHandlers, sortByLatest: commit };
}

/** What the host answered for one agent-control mutation. */
export type AgentControlSendResult =
  | { readonly ok: true; readonly undo?: UndoHandle | null }
  | { readonly ok: false; readonly code: string; readonly message: string };

/** How the panel reaches the daemon for session triage, inbox answers and held drafts. */
export interface SessionTriagePort {
  readonly send: (request: AgentControlRequest<unknown>) => Promise<AgentControlSendResult>;
  /** `mutation.failed` frames from the machine events socket; returns the unsubscribe. */
  readonly subscribeMutationFailed?: (handler: (event: MutationFailedEvent) => void) => () => void;
  readonly newRequestId?: () => string;
  readonly now?: () => Date;
}

const EMPTY_OVERLAY: TriageOverlay = new Map();
const EMPTY_IN_FLIGHT: ReadonlySet<string> = new Set();

function randomRequestId(): string {
  return globalThis.crypto?.randomUUID?.() ?? `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;
}

export const TRIAGE_CONFLICT_NOTICE = "This session changed on another device. Its newer state was kept.";

export interface SessionTriageApi {
  /** The snapshot with pending marks painted on; a newer episode always shows over them. */
  readonly apply: (snapshot: PanelSnapshot) => PanelSnapshot;
  readonly mark: (session: FleetSession, action: SessionTriageAction) => Promise<void>;
  readonly undo: (undo: SessionTriageUndo) => Promise<void>;
  /** A `mutation.failed` frame: rolls the optimistic row back. */
  readonly mutationFailed: (event: MutationFailedEvent) => void;
  /** Answers an inbox ask once; a second call for the same ask is ignored. */
  readonly answerInbox: (askId: string, answer: string, optionIndex?: number) => Promise<boolean>;
  readonly clearUnknownDraft: (sessionRef: SessionRef, draftRequestId: string) => Promise<boolean>;
  /** Session refs with a mark still on its way to the daemon. */
  readonly pending: ReadonlySet<SessionRef>;
}

/**
 * Optimistic Done / Snooze with an Undo toast carrying the daemon's `UndoHandle::SessionTriage`.
 * A refused mark, a stale Undo (`REQUEST_CONFLICT`) or a `mutation.failed` frame rolls the row
 * back by dropping its overlay entry, never by writing old state over the daemon's newer one.
 * Pass the daemon's `sessions` so settled marks the daemon has moved past are dropped.
 */
export function useSessionTriage(port: SessionTriagePort | null | undefined, sessions?: readonly FleetSession[]): SessionTriageApi {
  const [overlay, setOverlay] = useState<TriageOverlay>(EMPTY_OVERLAY);
  const overlayRef = useRef(overlay);
  overlayRef.current = overlay;
  const [inFlight, setInFlight] = useState<ReadonlySet<string>>(EMPTY_IN_FLIGHT);
  const inFlightRef = useRef(inFlight);
  inFlightRef.current = inFlight;
  const answeredRef = useRef(new Set<string>());
  const portRef = useRef(port);
  portRef.current = port;

  const put = useCallback((entry: TriageOverlayEntry) => {
    const next = new Map(overlayRef.current);
    next.set(entry.sessionRef, entry);
    overlayRef.current = next;
    setOverlay(next);
    const flying = new Set(inFlightRef.current);
    flying.add(entry.requestId);
    inFlightRef.current = flying;
    setInFlight(flying);
  }, []);

  /** The request got its answer: it is no longer pending, and with `drop` its row goes too. Returns whether a row went. */
  const settle = useCallback((requestId: string, drop: boolean): boolean => {
    if (inFlightRef.current.has(requestId)) {
      const flying = new Set(inFlightRef.current);
      flying.delete(requestId);
      inFlightRef.current = flying;
      setInFlight(flying);
    }
    if (!drop) return false;
    const { overlay: next, dropped } = dropTriageRequest(overlayRef.current, requestId);
    if (!dropped) return false;
    overlayRef.current = next;
    setOverlay(next);
    return true;
  }, []);

  const rollback = useCallback((requestId: string, code: string, message: string): boolean => {
    if (!settle(requestId, true)) return false;
    if (code === REQUEST_CONFLICT) {
      toast.info(tr(TRIAGE_CONFLICT_NOTICE, "이 세션은 다른 기기에서 바뀌어 최신 상태를 유지했습니다."));
    } else {
      toastError({ code, message }, tr("The session triage did not go through.", "세션 정리를 처리하지 못했습니다."));
    }
    return true;
  }, [settle]);

  const send = useCallback(async (request: AgentControlRequest<unknown>): Promise<AgentControlSendResult> => {
    const current = portRef.current;
    if (!current) {
      return {
        ok: false,
        code: "UNAVAILABLE",
        message: tr("This computer cannot take session triage.", "이 컴퓨터에서는 세션 정리를 처리할 수 없습니다."),
      };
    }
    try {
      return await current.send(request);
    } catch (error) {
      return { ok: false, code: "SEND_FAILED", message: error instanceof Error ? error.message : String(error) };
    }
  }, []);

  const requestId = useCallback(() => portRef.current?.newRequestId?.() ?? randomRequestId(), []);
  const now = useCallback(() => portRef.current?.now?.() ?? new Date(), []);

  const undo = useCallback(async (handle: SessionTriageUndo) => {
    const id = requestId();
    put({
      requestId: id,
      sessionRef: handle.sessionRef,
      episodeId: handle.expectedEpisode,
      baseRevision: handle.expectedRevision,
      patch: handle.previous,
    });
    const result = await send(undoSessionTriageRequest(handle, id));
    if (!result.ok) rollback(id, result.code, result.message);
    else settle(id, false);
  }, [put, requestId, rollback, send, settle]);

  const mark = useCallback(async (session: FleetSession, action: SessionTriageAction) => {
    const id = requestId();
    const at = now();
    const baseRevision = session.triageRevision ?? null;
    put({
      requestId: id,
      sessionRef: session.sessionRef,
      episodeId: session.episodeId ?? null,
      baseRevision,
      patch: optimisticTriagePatch(action, at),
    });
    const result = await send(sessionTriageRequest(session, action, at, id));
    if (!result.ok) {
      rollback(id, result.code, result.message);
      return;
    }
    // A mark made with no revision has nothing the daemon's snapshot can be judged against, so it
    // is dropped once confirmed rather than masking whatever another device does next.
    settle(id, baseRevision === null);
    const handle = parseSessionTriageUndo(result.undo, session.sessionRef);
    const label = `${SESSION_TRIAGE_LABELS[action]}: ${session.title}`;
    if (handle) toast(label, { action: { label: tr("Undo", "되돌리기"), onClick: () => void undo(handle) } });
    else toast(label);
  }, [now, put, requestId, rollback, send, settle, undo]);

  const mutationFailed = useCallback((event: MutationFailedEvent) => {
    rollback(event.requestId, event.code, event.message);
  }, [rollback]);

  const subscribe = port?.subscribeMutationFailed;
  useEffect(() => (subscribe ? subscribe(mutationFailed) : undefined), [subscribe, mutationFailed]);

  const answerInbox = useCallback(async (askId: string, answer: string, optionIndex?: number) => {
    if (answeredRef.current.has(askId)) return false;
    answeredRef.current.add(askId);
    const result = await send(inboxAnswerRequest(askId, answer, requestId(), optionIndex));
    if (!result.ok) {
      answeredRef.current.delete(askId);
      toastError({ code: result.code, message: result.message }, tr("The answer did not go through.", "답변을 보내지 못했습니다."));
    }
    return result.ok;
  }, [requestId, send]);

  const clearUnknownDraft = useCallback(async (sessionRef: SessionRef, draftRequestId: string) => {
    const result = await send(clearUnknownDraftRequest(sessionRef, draftRequestId, requestId()));
    if (!result.ok) {
      toastError({ code: result.code, message: result.message }, tr("The held draft was not cleared.", "보류된 초안을 비우지 못했습니다."));
    }
    return result.ok;
  }, [requestId, send]);

  useEffect(() => {
    if (!sessions) return;
    const next = pruneSettledTriageOverlay(overlayRef.current, sessions, inFlight);
    if (next === overlayRef.current) return;
    overlayRef.current = next;
    setOverlay(next);
  }, [sessions, inFlight]);

  const apply = useCallback((snapshot: PanelSnapshot) => withTriageOverlay(snapshot, overlay), [overlay]);
  const pending = new Set<SessionRef>();
  for (const entry of overlay.values()) if (inFlight.has(entry.requestId)) pending.add(entry.sessionRef);
  return { apply, mark, undo, mutationFailed, answerInbox, clearUnknownDraft, pending };
}
