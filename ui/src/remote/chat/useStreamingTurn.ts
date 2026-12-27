import { useCallback, useEffect, useRef, useState } from "react";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import {
  isStandalonePost,
  type CancelTurnResult,
  type ChatEvent,
  type ChatResult,
  type SupervisorToolCall,
} from "../../lib/supervisorChatTypes";
import { observeSupervisorChatEvent, resetSupervisorStreaming } from "../../lib/supervisorMoodStore";
import type { ActivityState } from "./MobileChatComponents";

export interface UseStreamingTurnOptions {
  client: SupervisorChatClient;
  /** Logical supervisor scope so two supervisors with the same threadId stay isolated. */
  supervisorId: string;
  /** Active thread id (null/undefined when no thread is selected). */
  threadId: string | null | undefined;
  /** Called when an authoritative turnAssistant/turnError/turnCancelled settles or fallback detects new threadEvents. */
  onReconcile?: () => void;
  /** Polling interval in ms for threadEvents fallback after socket drop (default: 2000). */
  fallbackPollMs?: number;
  /** Optional external socket connection state; defaults to true. */
  connected?: boolean;
}

export interface UseStreamingTurnResult {
  streamingText: string;
  streamingToolCalls: readonly SupervisorToolCall[];
  activeTurnId: string | null;
  activeRequestId: string | null;
  activityState: ActivityState;
  activityLabel: string | undefined;
  isStreaming: boolean;
  isStopping: boolean;
  stopLabel: string;
  usingFallback: boolean;
  lastError: string | null;
  lastCancelResult: CancelTurnResult | null;
  /** Null when there is nothing to stop, or a stop of the same turn is already on its way. */
  cancelTurn: (targetThreadId?: string, targetRequestId?: string) => Promise<ChatResult<CancelTurnResult> | null>;
  setSocketConnected: (connected: boolean) => void;
  reset: () => void;
}

/** A resume that has not brought the entry up to date yet; `afterSeq` is null to replay the turn whole. */
interface PendingResume {
  readonly afterSeq: number | null;
}

interface ThreadStreamEntry {
  /** The turn the streamed content and `lastSeq` belong to; it outlives the idle activity mark. */
  turnId: string | null;
  requestId: string | null;
  epoch: number;
  settledTurnIds: Set<string>;
  deltasBySeq: Map<number, string>;
  toolCallsById: Map<string, SupervisorToolCall>;
  streamingText: string;
  lastSeq: number | null;
  activityState: ActivityState;
  activityLabel: string | undefined;
  isStopping: boolean;
  stopInFlight: boolean;
  lastError: string | null;
  lastCancelResult: CancelTurnResult | null;
  lastFallbackEventCount: number;
  /** Set until a resume completes, so one that failed or was left behind is asked for again. */
  pendingResume: PendingResume | null;
}

function emptyEntry(): ThreadStreamEntry {
  return {
    turnId: null,
    requestId: null,
    epoch: 0,
    settledTurnIds: new Set(),
    deltasBySeq: new Map(),
    toolCallsById: new Map(),
    streamingText: "",
    lastSeq: null,
    activityState: "idle",
    activityLabel: undefined,
    isStopping: false,
    stopInFlight: false,
    lastError: null,
    lastCancelResult: null,
    lastFallbackEventCount: 0,
    pendingResume: null,
  };
}

/** Drops everything the entry holds of its turn, which is over or no longer the thread's turn. */
function clearStream(entry: ThreadStreamEntry): void {
  entry.epoch += 1;
  entry.deltasBySeq.clear();
  entry.toolCallsById.clear();
  entry.streamingText = "";
  entry.turnId = null;
  entry.requestId = null;
  entry.lastSeq = null;
  entry.activityState = "idle";
  entry.activityLabel = undefined;
  entry.isStopping = false;
  entry.stopInFlight = false;
  entry.pendingResume = null;
}

/** Makes room for a live frame of another turn, whose frames count from the start again. */
function startOtherTurn(entry: ThreadStreamEntry): void {
  const replay = entry.pendingResume !== null;
  clearStream(entry);
  entry.lastError = null;
  if (replay) entry.pendingResume = { afterSeq: null };
}

/**
 * Whether a terminal event may end the turn the entry holds. A backlogged host sends the next
 * turn's first frames before the previous turn's end, which must leave the next turn alone.
 */
function endsHeldTurn(
  entry: ThreadStreamEntry,
  endedTurnIds: readonly (string | undefined)[],
  requestId: string | undefined,
): boolean {
  if (entry.turnId === null || endedTurnIds.includes(entry.turnId)) return true;
  return !entry.requestId || !requestId || entry.requestId === requestId;
}

function isInFlight(entry: ThreadStreamEntry): boolean {
  return entry.streamingText.length > 0 || entry.activityState !== "idle" || entry.toolCallsById.size > 0;
}

function recordSettledTurn(entry: ThreadStreamEntry, turnId: string | null | undefined): void {
  if (!turnId) return;
  if (entry.settledTurnIds.size >= 32) {
    entry.settledTurnIds.clear();
  }
  entry.settledTurnIds.add(turnId);
}

function hasActiveToolCall(toolCallsById: Map<string, SupervisorToolCall>): boolean {
  for (const call of toolCallsById.values()) {
    if (call.status === "running" || call.status === "pending" || call.status === "in_progress") {
      return true;
    }
  }
  return false;
}

function eventTurnId(event: ChatEvent): string | null {
  switch (event.kind) {
    case "turnDelta":
    case "toolCallUpdated":
    case "activityChanged":
    case "turnAssistant":
    case "turnCancelled":
    case "turnError":
      return event.turnId ?? null;
    default:
      return null;
  }
}

function scopeKey(supervisorId: string, threadId: string): string {
  return `${supervisorId}\0${threadId}`;
}

function assembleDeltas(deltasBySeq: Map<number, string>): string {
  if (deltasBySeq.size === 0) return "";
  const ordered = Array.from(deltasBySeq.keys()).sort((a, b) => a - b);
  let out = "";
  for (const seq of ordered) {
    out += deltasBySeq.get(seq) ?? "";
  }
  return out;
}

interface Snapshot {
  streamingText: string;
  streamingToolCalls: readonly SupervisorToolCall[];
  activeTurnId: string | null;
  activeRequestId: string | null;
  activityState: ActivityState;
  activityLabel: string | undefined;
  isStreaming: boolean;
  isStopping: boolean;
  lastError: string | null;
  lastCancelResult: CancelTurnResult | null;
}

function snapshotOf(entry: ThreadStreamEntry): Snapshot {
  return {
    streamingText: entry.streamingText,
    streamingToolCalls: Array.from(entry.toolCallsById.values()),
    activeTurnId: entry.activityState === "idle" ? null : entry.turnId,
    activeRequestId: entry.requestId,
    activityState: entry.activityState,
    activityLabel: entry.activityLabel,
    isStreaming: isInFlight(entry),
    isStopping: entry.isStopping,
    lastError: entry.lastError,
    lastCancelResult: entry.lastCancelResult,
  };
}

const EMPTY_SNAPSHOT: Snapshot = snapshotOf(emptyEntry());

const RESUME_RETRY_BASE_MS = 1_000;
const RESUME_RETRY_MAX_MS = 30_000;

function isOlderHolderResumeUnsupported(code: string, status: number | null): boolean {
  return (
    code === "INVALID_REQUEST" ||
    code === "NOT_FOUND" ||
    code === "OP_UNAVAILABLE" ||
    status === 400 ||
    status === 404
  );
}

export function useStreamingTurn({
  client,
  supervisorId,
  threadId,
  onReconcile,
  fallbackPollMs = 2000,
  connected = true,
}: UseStreamingTurnOptions): UseStreamingTurnResult {
  const entriesRef = useRef<Map<string, ThreadStreamEntry>>(new Map());
  const onReconcileRef = useRef(onReconcile);
  onReconcileRef.current = onReconcile;

  const activeKey = threadId ? scopeKey(supervisorId, threadId) : null;
  const activeKeyRef = useRef(activeKey);
  activeKeyRef.current = activeKey;

  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const [socketConnected, setSocketConnected] = useState(connected);
  useEffect(() => {
    setSocketConnected(connected);
  }, [connected]);

  const getOrCreateEntry = useCallback((key: string): ThreadStreamEntry => {
    let entry = entriesRef.current.get(key);
    if (!entry) {
      entry = emptyEntry();
      entriesRef.current.set(key, entry);
    }
    return entry;
  }, []);

  const [snapshot, setSnapshot] = useState<Snapshot>(() => {
    if (!activeKey) return EMPTY_SNAPSHOT;
    const existing = entriesRef.current.get(activeKey);
    return existing ? snapshotOf(existing) : EMPTY_SNAPSHOT;
  });

  const needsResumeRef = useRef(!socketConnected);

  // Switch displayed snapshot cleanly whenever (supervisorId, threadId) changes. Nothing updated the
  // thread while another one was open, so a turn it left in flight has to be resumed.
  useEffect(() => {
    if (!activeKey) {
      setSnapshot(EMPTY_SNAPSHOT);
      return;
    }
    const existing = entriesRef.current.get(activeKey);
    if (existing && isInFlight(existing)) needsResumeRef.current = true;
    setSnapshot(existing ? snapshotOf(existing) : EMPTY_SNAPSHOT);
  }, [activeKey]);

  const commitIfActive = useCallback((key: string, entry: ThreadStreamEntry) => {
    if (!mountedRef.current) return;
    if (activeKeyRef.current === key) {
      setSnapshot(snapshotOf(entry));
    }
  }, []);

  const applyChatEvent = useCallback(
    (currentKey: string, currentThreadId: string, event: ChatEvent): { terminal: boolean } => {
      // Frames and the terminal event travel on separate channels, so a frame can arrive after its
      // turn ended. It must not bring the finished reply back.
      if (
        (event.kind === "turnDelta" || event.kind === "toolCallUpdated" || event.kind === "activityChanged") &&
        event.threadId === currentThreadId &&
        entriesRef.current.get(currentKey)?.settledTurnIds.has(event.turnId)
      ) {
        return { terminal: false };
      }
      observeSupervisorChatEvent(supervisorId, event);

      const endTurn = (
        entry: ThreadStreamEntry,
        endedTurnIds: readonly (string | undefined)[],
        requestId: string | undefined,
        error: string | null,
      ): boolean => {
        const ended = endsHeldTurn(entry, endedTurnIds, requestId);
        if (ended) {
          clearStream(entry);
          entry.lastError = error;
          commitIfActive(currentKey, entry);
        }
        onReconcileRef.current?.();
        return ended;
      };

      if (event.kind === "turnDelta") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        if (entry.turnId !== null && entry.turnId !== event.turnId) {
          startOtherTurn(entry);
        }
        entry.turnId = event.turnId;
        entry.requestId = event.requestId;
        entry.lastSeq = entry.lastSeq === null ? event.seq : Math.max(entry.lastSeq, event.seq);
        if (entry.deltasBySeq.has(event.seq)) {
          return { terminal: false };
        }
        entry.deltasBySeq.set(event.seq, event.delta);
        entry.streamingText = assembleDeltas(entry.deltasBySeq);
        if (entry.activityState === "idle") {
          entry.activityState = "thinking";
        }
        commitIfActive(currentKey, entry);
        return { terminal: false };
      }

      if (event.kind === "toolCallUpdated") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        if (entry.turnId !== null && entry.turnId !== event.turnId) {
          startOtherTurn(entry);
        }
        entry.turnId = event.turnId;
        entry.requestId = event.requestId;
        entry.lastSeq = entry.lastSeq === null ? event.seq : Math.max(entry.lastSeq, event.seq);
        entry.toolCallsById.set(event.callId, {
          callId: event.callId,
          name: event.name,
          status: event.status,
          summary: event.summary ?? null,
          ok: event.ok ?? null,
        });
        if (event.status === "running" || event.status === "pending" || event.status === "in_progress") {
          entry.activityState = "running_tool";
          entry.activityLabel = event.name;
        } else if (entry.activityState === "running_tool" && !hasActiveToolCall(entry.toolCallsById)) {
          entry.activityState = "thinking";
          entry.activityLabel = undefined;
        } else if (entry.activityState === "idle") {
          entry.activityState = "thinking";
        }
        commitIfActive(currentKey, entry);
        return { terminal: false };
      }

      if (event.kind === "activityChanged") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        if (entry.turnId !== null && entry.turnId !== event.turnId) {
          startOtherTurn(entry);
        }
        entry.activityState = event.state;
        entry.activityLabel = event.label;
        if (event.state === "idle") {
          entry.isStopping = false;
          entry.stopInFlight = false;
        } else {
          entry.turnId = event.turnId;
        }
        commitIfActive(currentKey, entry);
        return { terminal: false };
      }

      if (event.kind === "turnAssistant") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        recordSettledTurn(entry, event.turnId);
        // The held turn may not have told its request id yet, so the id cannot tell them apart.
        if (isStandalonePost(event)) {
          onReconcileRef.current?.();
          return { terminal: false };
        }
        return { terminal: endTurn(entry, [event.turnId], event.requestId, null) };
      }

      if (event.kind === "turnCancelled") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        // `turnId` is the user's turn; the frames carried the assistant's.
        recordSettledTurn(entry, event.turnId);
        recordSettledTurn(entry, event.assistantTurnId);
        return { terminal: endTurn(entry, [event.turnId, event.assistantTurnId], event.requestId, null) };
      }

      if (event.kind === "turnError") {
        if (event.threadId !== currentThreadId) return { terminal: false };
        const entry = getOrCreateEntry(currentKey);
        recordSettledTurn(entry, event.turnId);
        // The error names only the user's turn: the reply it ended is the one held for that request.
        if (event.requestId && event.requestId === entry.requestId) recordSettledTurn(entry, entry.turnId);
        return { terminal: endTurn(entry, [event.turnId], event.requestId, event.error) };
      }

      return { terminal: false };
    },
    [commitIfActive, getOrCreateEntry, supervisorId],
  );

  useEffect(() => {
    if (!threadId || !activeKey) return;
    const currentKey = activeKey;
    const currentThreadId = threadId;

    const unsubscribe = client.subscribe((event: ChatEvent) => {
      applyChatEvent(currentKey, currentThreadId, event);
    });

    return () => {
      unsubscribe();
    };
  }, [activeKey, applyChatEvent, client, threadId]);

  // On socket reconnect, or on coming back to a thread left in flight, resume missed frames via
  // ResumeStream(afterSeq) and fall back silently to threadDetail/threadEvents reconciliation when
  // talking to an older holder (400/404). Any other failure is retried while the turn is held.
  useEffect(() => {
    if (!socketConnected) {
      needsResumeRef.current = true;
      return;
    }
    if (!threadId || !activeKey) return;
    if (!needsResumeRef.current && !entriesRef.current.get(activeKey)?.pendingResume) return;
    needsResumeRef.current = false;
    if (typeof client.resumeStream !== "function") return;

    const currentKey = activeKey;
    const currentThreadId = threadId;
    let cancelled = false;
    let retryTimer: ReturnType<typeof setTimeout> | undefined;

    const resume = async (attempt: number): Promise<void> => {
      const entry = getOrCreateEntry(currentKey);
      const { epoch: startEpoch, turnId: startTurnId, lastSeq: startSeq } = entry;
      const hadInFlight = isInFlight(entry);
      if (hadInFlight) entry.pendingResume ??= { afterSeq: startSeq };
      const res = await client.resumeStream(currentThreadId, entry.pendingResume?.afterSeq ?? undefined);
      if (cancelled || !mountedRef.current) return;
      const beforeReplay = getOrCreateEntry(currentKey);
      const epochAdvanced = beforeReplay.epoch !== startEpoch;
      if (!res.ok) {
        if (isOlderHolderResumeUnsupported(res.error.code, res.error.status)) {
          // Nothing can say whether the held turn still runs. Unless it just streamed on, the
          // reloaded thread shows it better than a reply that may never finish here.
          if (hadInFlight && !epochAdvanced && beforeReplay.lastSeq === startSeq) {
            clearStream(beforeReplay);
            commitIfActive(currentKey, beforeReplay);
            resetSupervisorStreaming(supervisorId);
          }
          beforeReplay.pendingResume = null;
          onReconcileRef.current?.();
        } else if (beforeReplay.pendingResume) {
          retryTimer = setTimeout(() => {
            // The turn may have ended live while this waited.
            if (getOrCreateEntry(currentKey).pendingResume) void resume(attempt + 1);
          }, Math.min(RESUME_RETRY_BASE_MS * 2 ** attempt, RESUME_RETRY_MAX_MS));
        }
        return;
      }

      const snap = res.value;
      const snapTurnSettled = Boolean(snap.turnId && beforeReplay.settledTurnIds.has(snap.turnId));
      const snapRunning = snap.state !== "idle";
      // The thread went on to another turn, whose frames count from the start again: the cursor
      // was the old turn's, so what came back may lack the beginning of the new one.
      if (
        startTurnId !== null &&
        snap.turnId &&
        snap.turnId !== startTurnId &&
        !snapTurnSettled &&
        (!epochAdvanced || (snapRunning && beforeReplay.turnId === snap.turnId))
      ) {
        if (!epochAdvanced) {
          recordSettledTurn(beforeReplay, startTurnId);
          clearStream(beforeReplay);
          commitIfActive(currentKey, beforeReplay);
          if (!snapRunning) resetSupervisorStreaming(supervisorId);
        }
        onReconcileRef.current?.();
        if (snapRunning) {
          beforeReplay.pendingResume = { afterSeq: null };
          await resume(0);
        }
        return;
      }
      beforeReplay.pendingResume = null;
      const liveMovedToNewerTurn = Boolean(
        beforeReplay.turnId && snap.turnId && beforeReplay.turnId !== snap.turnId,
      );
      if (epochAdvanced || snapTurnSettled || liveMovedToNewerTurn) {
        if (snap.gap) {
          onReconcileRef.current?.();
        }
        return;
      }

      const ordered = [...snap.frames].sort((a, b) => a.seq - b.seq);
      let sawTerminal = false;
      for (const frame of ordered) {
        const tid = eventTurnId(frame.event);
        if (tid && getOrCreateEntry(currentKey).settledTurnIds.has(tid)) {
          continue;
        }
        const outcome = applyChatEvent(currentKey, currentThreadId, frame.event);
        if (outcome.terminal) sawTerminal = true;
      }

      const latestEntry = getOrCreateEntry(currentKey);
      if (snap.state === "setting_up" || snap.state === "streaming") {
        if (
          !sawTerminal &&
          latestEntry.epoch === startEpoch &&
          (!snap.turnId || !latestEntry.settledTurnIds.has(snap.turnId))
        ) {
          if (snap.turnId) latestEntry.turnId = snap.turnId;
          if (snap.requestId) latestEntry.requestId = snap.requestId;
          if (snap.lastSeq > (latestEntry.lastSeq ?? -1)) {
            latestEntry.lastSeq = snap.lastSeq;
          }
          if (latestEntry.activityState === "idle") {
            latestEntry.activityState = "thinking";
          }
          commitIfActive(currentKey, latestEntry);
        }
      } else if (snap.state === "idle" && hadInFlight && !sawTerminal && latestEntry.epoch === startEpoch) {
        clearStream(latestEntry);
        commitIfActive(currentKey, latestEntry);
        resetSupervisorStreaming(supervisorId);
        onReconcileRef.current?.();
        return;
      }

      if (snap.gap && !sawTerminal) {
        onReconcileRef.current?.();
      }
    };

    void resume(0);

    return () => {
      cancelled = true;
      clearTimeout(retryTimer);
    };
  }, [activeKey, applyChatEvent, client, commitIfActive, getOrCreateEntry, socketConnected, supervisorId, threadId]);

  const usingFallback = Boolean(threadId) && !socketConnected;

  // Socket-drop fallback: poll threadEvents until live stream reconnects.
  useEffect(() => {
    if (!usingFallback || !threadId || !activeKey) return;
    const currentKey = activeKey;
    let cancelled = false;

    const poll = async () => {
      const result = await client.threadEvents(threadId);
      if (cancelled || !mountedRef.current || !result.ok) return;
      const entry = getOrCreateEntry(currentKey);
      const scopedEvents = result.value.events.filter((ev) => {
        const evSupervisor = (ev as { supervisorId?: string }).supervisorId;
        return evSupervisor === undefined || evSupervisor === supervisorId;
      });
      const count = scopedEvents.length;
      if (count > entry.lastFallbackEventCount) {
        entry.lastFallbackEventCount = count;
        onReconcileRef.current?.();
      }
    };

    void poll();
    const timer = setInterval(() => {
      void poll();
    }, fallbackPollMs);

    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [activeKey, client, fallbackPollMs, getOrCreateEntry, supervisorId, threadId, usingFallback]);

  const cancelTurn = useCallback(
    async (
      targetThreadId?: string,
      targetRequestId?: string,
    ): Promise<ChatResult<CancelTurnResult> | null> => {
      const tid = targetThreadId ?? threadId;
      if (!tid) return null;
      const key = scopeKey(supervisorId, tid);
      const entry = getOrCreateEntry(key);
      const rid = targetRequestId ?? entry.requestId;
      if (!rid) return null;

      // Idempotent guard against rapid double-click while this turn's cancel is already in flight.
      if (entry.requestId === rid && (entry.stopInFlight || entry.isStopping)) {
        return null;
      }

      entry.requestId = rid;
      entry.isStopping = true;
      entry.stopInFlight = true;
      commitIfActive(key, entry);

      const res = await client.cancelTurn(tid, rid);
      if (!mountedRef.current) return res;
      entry.stopInFlight = false;

      if (res.ok) {
        entry.lastCancelResult = res.value;
        if (!res.value.cancelled) {
          entry.isStopping = false;
          if (
            res.value.status === "completed" ||
            res.value.status === "cancelled" ||
            res.value.status === "not_running"
          ) {
            // Nothing more will come to end the partial reply, so the reloaded thread replaces it.
            if (entry.requestId === rid && isInFlight(entry)) {
              clearStream(entry);
              resetSupervisorStreaming(supervisorId);
              if (activeKeyRef.current === key) onReconcileRef.current?.();
            }
          }
        }
      } else {
        entry.isStopping = false;
        entry.lastError = res.error.userMessage ?? res.error.message;
      }
      commitIfActive(key, entry);
      return res;
    },
    [client, commitIfActive, getOrCreateEntry, supervisorId, threadId],
  );

  const reset = useCallback(() => {
    if (!activeKey) return;
    entriesRef.current.set(activeKey, emptyEntry());
    setSnapshot(EMPTY_SNAPSHOT);
  }, [activeKey]);

  return {
    ...snapshot,
    stopLabel: snapshot.isStopping ? "Stopping..." : "Stop",
    usingFallback,
    cancelTurn,
    setSocketConnected,
    reset,
  };
}
