// The phone panel's data: GET /api/v1/supervisor/panel on the hub host, then `panel.*` owner
// frames from that host's `/api/v1/events` (through the supervisor frame bus). It subscribes
// before it fetches; a subscribe, lag or restart boundary refetches once. It polls only after a
// read that got no answer, until one does.
// Actions are direct hub routes (answer, pause, converse); each refetches on success so the
// card leaves.
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import {
  parseConverseReply,
  type PanelActionResult,
  type PanelActions,
  type PanelDecisionTarget,
} from "../../lib/supervisorPanel/actions";
import type { PanelEvent, PanelSnapshot, PrLane } from "../../lib/supervisorPanel/contract";
import { botTrouble } from "../../lib/supervisorBots";
import { parseTranscriptPage, type TranscriptPageLoader } from "../../lib/supervisorPanel/transcript";
import { useTranscript, type TranscriptSource } from "../../lib/supervisorPanel/useTranscript";
import type { SupervisorFrameBus } from "../home/machineSupervisorSources";
import { isResyncBoundaryFrame, isSupervisorChangedFrame, SUPERVISOR_OFFLINE, type SupervisorFetch } from "../remoteSupervisor";
import { reconnectingText, useReconnectRetry } from "../../lib/supervisorConnection";
import { applyPanelEvent, parsePanelFrame } from "./panelModel";

export type { PanelActionResult };

export type PanelState =
  | { readonly kind: "loading" }
  | { readonly kind: "ready"; readonly snapshot: PanelSnapshot }
  /** The host has no panel route (404): the caller keeps the previous home until it does. */
  | { readonly kind: "unsupported" }
  /** No answer: the panel asks again on its own. `gone`: the computer no longer serves this bot, so nothing older stays. */
  | { readonly kind: "reconnecting"; readonly gone?: boolean; readonly error?: unknown }
  /** No computer hosts the chosen bot; `message` says what to do about it. */
  | { readonly kind: "unhosted"; readonly message: string };

function decode(body: Uint8Array | string): unknown {
  try {
    return JSON.parse(typeof body === "string" ? body : new TextDecoder().decode(body));
  } catch {
    return null;
  }
}

function isSnapshot(value: unknown): value is PanelSnapshot {
  if (!value || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return Array.isArray(record.decisions) && Array.isArray(record.handling) && Array.isArray(record.sessions) && Array.isArray(record.log);
}

function isPrLane(value: unknown): value is PrLane {
  if (!value || typeof value !== "object") return false;
  const record = value as Record<string, unknown>;
  return Array.isArray(record.prs) && typeof record.refreshedAtMs === "number";
}

/** `GET /api/v1/supervisor/prs`: the lane the panel's Pull requests section draws. */
export async function fetchPrLane(fetchLike: SupervisorFetch): Promise<PrLane | null> {
  let res;
  try {
    res = await fetchLike("/api/v1/supervisor/prs");
  } catch {
    return null;
  }
  if (res.status < 200 || res.status >= 300) return null;
  const data = decode(res.body);
  return isPrLane(data) ? data : null;
}

export async function fetchPanel(fetchLike: SupervisorFetch): Promise<PanelState> {
  let res;
  try {
    res = await fetchLike("/api/v1/supervisor/panel");
  } catch (error) {
    console.warn("supervisor panel: no answer", error);
    return { kind: "reconnecting", error };
  }
  if (res.status === 404) return { kind: "unsupported" };
  if (res.status === 409) {
    const rawError = (decode(res.body) as { error?: unknown } | null)?.error;
    const refusal = botTrouble(rawError);
    if (refusal?.code === "SUPERVISOR_NOT_HOSTED") return { kind: "reconnecting", gone: true, error: rawError ?? refusal };
  }
  if (res.status < 200 || res.status >= 300) {
    const rawError = (decode(res.body) as { error?: unknown } | null)?.error;
    return { kind: "reconnecting", error: rawError ?? { code: `HTTP_${res.status}` } };
  }
  const data = decode(res.body);
  if (!isSnapshot(data)) return { kind: "reconnecting" };
  const record = data as unknown as Partial<PanelSnapshot>;
  return { kind: "ready", snapshot: { ...data, rules: record.rules ?? [], paused: record.paused === true, setupRequired: record.setupRequired === true } };
}

function jsonPost(body: unknown) {
  return body === undefined
    ? { method: "POST" }
    : { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify(body) };
}

/**
 * The codes a daemon handover answers with while the owner updates: the request was refused before
 * it ran (or, for a converse, its wait ended with the message stored and the turn going on), so the
 * same request goes again and nothing runs twice.
 */
const HANDOVER_RETRY_CODES: ReadonlySet<string> = new Set([
  "SUPERVISOR_REPLY_HANDED_OVER",
  "HANDOVER_BUSY",
  "DAEMON_DRAINING",
  "DAEMON_RETIRING",
]);
/** As many tries as the desktop app makes (`REPLY_REATTACH_ATTEMPTS`). */
export const HANDOVER_RETRY_ATTEMPTS = 8;

function refusalCodes(body: Uint8Array | string): string[] {
  const error = (decode(body) as { error?: { code?: unknown; details?: { code?: unknown } } } | null)?.error;
  return [error?.code, error?.details?.code].filter((code): code is string => typeof code === "string");
}

/**
 * `stored`: the refusal says the holder kept the message and its turn goes on; only the wait for
 * the reply ended (`SUPERVISOR_REPLY_HANDED_OVER`).
 */
type Sent = {
  readonly result: PanelActionResult;
  readonly handover: boolean;
  readonly unreachable: boolean;
  readonly stored: boolean;
  /** `MHC_NOT_RUNNING`: right after a handover commit the successor's hub is not up yet. */
  readonly starting: boolean;
};

async function postOnce(fetchLike: SupervisorFetch, path: string, body?: unknown): Promise<Sent> {
  try {
    const res = await fetchLike(path, jsonPost(body));
    if (res.status >= 200 && res.status < 300) {
      const reply = parseConverseReply(decode(res.body));
      return { result: reply ? { ok: true, reply } : { ok: true }, handover: false, unreachable: false, stored: false, starting: false };
    }
    const codes = res.status === 503 ? refusalCodes(res.body) : [];
    const handover = codes.some((code) => HANDOVER_RETRY_CODES.has(code));
    return {
      handover,
      unreachable: false,
      stored: codes.includes("SUPERVISOR_REPLY_HANDED_OVER"),
      starting: codes.includes("MHC_NOT_RUNNING"),
      result: {
        ok: false,
        stale: res.status === 409,
        ...(res.status >= 500 ? { code: `HTTP_${res.status}` } : {}),
        message:
          res.status === 403
            ? "This phone can only view the panel."
            : res.status === 404
              ? "This computer doesn't support that yet. Update Ferryx on it."
              : "That didn't go through.",
      },
    };
  } catch {
    return {
      result: { ok: false, stale: false, message: reconnectingText(), code: SUPERVISOR_OFFLINE },
      handover: false,
      unreachable: true,
      stored: false,
      starting: false,
    };
  }
}

/**
 * One write that rides out a daemon update: a handover refusal sends the same body again after a
 * bounded backoff. A converse (`sameRequest`, keyed by its requestId) also goes again when the
 * computer drops the connection mid-update, since the hub joins a repeated id to its one turn.
 */
export async function postThroughHandover(
  fetchLike: SupervisorFetch,
  path: string,
  body: unknown,
  options: { readonly sameRequest: boolean; readonly wait: (attempt: number) => Promise<void> },
): Promise<PanelActionResult> {
  let handedOver = false;
  let stored = false;
  for (let attempt = 0; ; attempt += 1) {
    const sent = await postOnce(fetchLike, path, body);
    handedOver ||= sent.handover;
    stored ||= sent.stored;
    // After a hand-over the computer may drop the connection mid-update, and for about a second
    // the successor answers MHC_NOT_RUNNING until its hub is up: the same converse goes again.
    const again = sent.handover || (options.sameRequest && handedOver && (sent.unreachable || sent.starting));
    if (!again || attempt + 1 >= HANDOVER_RETRY_ATTEMPTS) {
      if (!again) return sent.result;
      // The holder kept the message and its turn goes on: it is sent, and its reply comes with
      // the transcript. A failure here would invite a resend under a new request id, which is a
      // second turn.
      if (options.sameRequest && stored) return { ok: true };
      return { ok: false, stale: false, message: reconnectingText(), code: SUPERVISOR_OFFLINE };
    }
    await options.wait(attempt + 1);
  }
}

const backoff = (attempt: number) => new Promise<void>((resolve) => setTimeout(resolve, 250 * attempt));

/** One transcript page from `GET /api/v1/supervisor/transcript?cursor=`, the same page the desktop reads. */
export function transcriptLoaderFor(fetchLike: SupervisorFetch): TranscriptPageLoader {
  return async (cursor) => {
    const res = await fetchLike(`/api/v1/supervisor/transcript?cursor=${cursor}`);
    if (res.status < 200 || res.status >= 300) throw new Error(`transcript read failed (${res.status})`);
    const page = parseTranscriptPage(decode(res.body));
    if (!page) throw new Error("the transcript reply was not a transcript page");
    return page;
  };
}

export type PhonePanel = {
  readonly state: PanelState;
  /** The hub's pull-request lane; null until read or when the host has no route for it. */
  readonly prLane: PrLane | null;
  /** Refetches; the promise settles when the new snapshot is in (pull-to-refresh holds on it). */
  readonly refresh: () => Promise<void>;
  /** The panel's writes, as direct hub routes; `openSession` is filled in by the caller. */
  readonly actions: Omit<PanelActions, "openSession">;
  /** The stored conversation: prompts, Replies and reports, with its export. */
  readonly transcript: TranscriptSource;
};

type Held = { readonly scope: string; readonly state: PanelState; readonly prLane: PrLane | null; /** The last read got no answer. */ readonly lost: boolean };

function emptyHeld(scope: string): Held {
  return { scope, state: { kind: "loading" }, prLane: null, lost: false };
}

export function usePhonePanel(input: {
  readonly hostId: string | null;
  readonly fetchFor: (machineId: string) => SupervisorFetch | null;
  readonly bus: SupervisorFrameBus;
  readonly enabled: boolean;
  /** The bot and computer being shown; an answer read for another one is dropped. */
  readonly scope?: string;
  /** Whether the owner takes a written reply to a decision; an older one does not. */
  readonly decisionReply?: boolean;
  /** The pause before the next try of a write a daemon update refused; tests resolve it at once. */
  readonly handoverWait?: (attempt: number) => Promise<void>;
}): PhonePanel {
  const { hostId, fetchFor, bus, enabled, scope = "", decisionReply = false, handoverWait = backoff } = input;
  const scopeRef = useRef(scope);
  scopeRef.current = scope;
  const [held, setHeld] = useState<Held>(() => emptyHeld(scope));
  const write = useCallback((forScope: string, change: (previous: Held) => Partial<Held>) => {
    setHeld((previous) => {
      if (forScope !== scopeRef.current) return previous;
      const base = previous.scope === forScope ? previous : emptyHeld(forScope);
      return { ...base, ...change(base) };
    });
  }, []);
  const { state, prLane, lost } = held.scope === scope ? held : emptyHeld(scope);
  const fetchLike = enabled && hostId ? fetchFor(hostId) : null;
  const fetchRef = useRef(fetchLike);
  fetchRef.current = fetchLike;
  const seqRef = useRef(0);
  // Events that arrive while a read is in flight: that read may predate them, so they are
  // replayed onto it. Null when no read is running.
  const journalRef = useRef<PanelEvent[] | null>(null);
  const loadTranscript = useMemo(() => (fetchLike ? transcriptLoaderFor(fetchLike) : null), [fetchLike]);
  const transcript = useTranscript(loadTranscript, state);
  const refreshTranscript = transcript.refresh;

  const refresh = useCallback(async () => {
    const current = fetchRef.current;
    const forScope = scopeRef.current;
    if (!current) return;
    const seq = (seqRef.current += 1);
    journalRef.current = [];
    const next = await fetchPanel(current);
    // Only the latest read wins; a failed refetch keeps the last good snapshot on screen, unless
    // the computer stopped serving it.
    if (seqRef.current !== seq) return;
    const missed = journalRef.current ?? [];
    journalRef.current = null;
    const unanswered = next.kind === "reconnecting";
    write(forScope, (previous) => {
      if (next.kind === "ready") return { lost: false, state: { kind: "ready", snapshot: missed.reduce(applyPanelEvent, next.snapshot) } };
      return next.kind === "reconnecting" && !next.gone && previous.state.kind === "ready" ? { lost: true } : { state: next, lost: unanswered };
    });
    if (unanswered) return;
    // The lane rides with the panel: a pull-to-refresh reads both.
    const lane = await fetchPrLane(current);
    write(forScope, () => ({ prLane: lane }));
  }, [write]);

  useEffect(() => {
    if (!enabled || !hostId || !fetchLike) {
      write(scope, () => ({ state: { kind: "loading" }, lost: false }));
      return;
    }
    const unsubscribe = bus.subscribe(hostId, (frame) => {
      if (isSupervisorChangedFrame(frame)) void refreshTranscript();
      if (isResyncBoundaryFrame(frame)) {
        void refresh();
        return;
      }
      const event = parsePanelFrame(frame);
      if (!event) return;
      // The lane is not part of the snapshot: its own frame replaces it whole.
      if (event.type === "panel.prs") {
        write(scope, () => ({ prLane: event.lane }));
        return;
      }
      // Sidebar lifecycle rows are applied by useRemoteSidebarModel, not this fleet snapshot.
      if (event.type === "panel.lanes") return;
      journalRef.current?.push(event);
      write(scope, (previous) => (previous.state.kind === "ready" ? { state: { kind: "ready", snapshot: applyPanelEvent(previous.state.snapshot, event) } } : {}));
    });
    void refresh();
    return unsubscribe;
    // The fetch identity changes with the tunnel; a replaced tunnel resubscribes and refetches.
  }, [enabled, hostId, fetchLike, bus, refresh, refreshTranscript, scope, write]);

  useReconnectRetry(lost, refresh);

  const act = useCallback(
    async (path: string, body?: unknown, sameRequest = false): Promise<PanelActionResult> => {
      // Drawn for another bot: nothing is sent.
      if (scopeRef.current !== scope) return { ok: false, stale: false, message: "You switched bots, so nothing was sent." };
      const current = fetchRef.current;
      if (!current) return { ok: false, stale: false, message: reconnectingText(), code: SUPERVISOR_OFFLINE };
      const result = await postThroughHandover(current, path, body, { sameRequest, wait: handoverWait });
      // A stale answer means the card moved on: read the truth again.
      if (result.ok || result.stale) await refresh();
      return result;
    },
    [refresh, scope, handoverWait],
  );

  const answerPath = (decision: PanelDecisionTarget) =>
    `/api/v1/supervisor/decisions/${encodeURIComponent(decision.sessionRef)}/answer`;
  const actions: PhonePanel["actions"] = {
    answer: (decision, optionIndex) =>
      act(answerPath(decision), {
        promptId: decision.promptId,
        screenRevision: decision.screenRevision,
        optionIndex,
      }),
    // Fenced like a tap: the owner re-reads the screen against this revision before typing.
    ...(decisionReply
      ? {
          reply: (decision: PanelDecisionTarget, customText: string) =>
            act(answerPath(decision), {
              promptId: decision.promptId,
              screenRevision: decision.screenRevision,
              customText,
            }),
        }
      : {}),
    setPaused: (paused) => act("/api/v1/supervisor/pause", { paused }),
    setLanePaused: (laneKey, paused) => act("/api/v1/supervisor/pause", { laneKey, paused }),
    // One requestId per message, kept across every try: the hub joins a repeated id to its one
    // turn and answers the stored reply, so a daemon update never types the message twice.
    converse: (text, mentions) =>
      act("/api/v1/supervisor/converse", { text, mentions: [...mentions], requestId: globalThis.crypto.randomUUID() }, true),
    stop: (sessionRef) => act(`/api/v1/sessions/${encodeURIComponent(sessionRef)}/stop`),
    undo: (actionId) => act(`/api/v1/supervisor/actions/${actionId}/undo`),
    turnOn: () => act("/api/v1/supervisor/start"),
  };
  return { state, prLane, refresh, actions, transcript };
}
