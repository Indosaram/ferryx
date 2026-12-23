import { useCallback, useEffect, useRef, useState } from "react";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import type { CancelTurnResult, ChatEvent, ChatResult } from "../../lib/supervisorChatTypes";
import type { ActivityState } from "./MobileChatComponents";

export interface UseStreamingTurnOptions {
  client: SupervisorChatClient;
  /** Logical supervisor scope so two supervisors with the same threadId stay isolated. */
  supervisorId: string;
  /** Active thread id (null/undefined when no thread is selected). */
  threadId: string | null | undefined;
  /** Called when an authoritative turnAssistant/turnError settles or fallback detects new threadEvents. */
  onReconcile?: () => void;
  /** Polling interval in ms for threadEvents fallback after socket drop (default: 2000). */
  fallbackPollMs?: number;
  /** Optional external socket connection state; defaults to true. */
  connected?: boolean;
}

export interface UseStreamingTurnResult {
  streamingText: string;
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

interface ThreadStreamEntry {
  turnId: string | null;
  requestId: string | null;
  deltasBySeq: Map<number, string>;
  streamingText: string;
  activityState: ActivityState;
  activityLabel: string | undefined;
  isStopping: boolean;
  stopInFlight: boolean;
  lastError: string | null;
  lastCancelResult: CancelTurnResult | null;
  lastFallbackEventCount: number;
}

function emptyEntry(): ThreadStreamEntry {
  return {
    turnId: null,
    requestId: null,
    deltasBySeq: new Map(),
    streamingText: "",
    activityState: "idle",
    activityLabel: undefined,
    isStopping: false,
    stopInFlight: false,
    lastError: null,
    lastCancelResult: null,
    lastFallbackEventCount: 0,
  };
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
  const isStreaming =
    entry.streamingText.length > 0 || entry.activityState !== "idle";
  return {
    streamingText: entry.streamingText,
    activeTurnId: entry.turnId,
    activeRequestId: entry.requestId,
    activityState: entry.activityState,
    activityLabel: entry.activityLabel,
    isStreaming,
    isStopping: entry.isStopping,
    lastError: entry.lastError,
    lastCancelResult: entry.lastCancelResult,
  };
}

const EMPTY_SNAPSHOT: Snapshot = snapshotOf(emptyEntry());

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

  // Switch displayed snapshot cleanly whenever (supervisorId, threadId) changes.
  useEffect(() => {
    if (!activeKey) {
      setSnapshot(EMPTY_SNAPSHOT);
      return;
    }
    const existing = entriesRef.current.get(activeKey);
    setSnapshot(existing ? snapshotOf(existing) : EMPTY_SNAPSHOT);
  }, [activeKey]);

  const commitIfActive = useCallback((key: string, entry: ThreadStreamEntry) => {
    if (!mountedRef.current) return;
    if (activeKeyRef.current === key) {
      setSnapshot(snapshotOf(entry));
    }
  }, []);

  useEffect(() => {
    if (!threadId || !activeKey) return;
    const currentKey = activeKey;

    const unsubscribe = client.subscribe((event: ChatEvent) => {
      if (event.kind === "turnDelta") {
        if (event.threadId !== threadId) return;
        const entry = getOrCreateEntry(currentKey);
        if (entry.turnId !== null && entry.turnId !== event.turnId) {
          entry.deltasBySeq.clear();
          entry.streamingText = "";
          entry.lastError = null;
          entry.isStopping = false;
          entry.stopInFlight = false;
        }
        entry.turnId = event.turnId;
        entry.requestId = event.requestId;
        if (entry.deltasBySeq.has(event.seq)) {
          return;
        }
        entry.deltasBySeq.set(event.seq, event.delta);
        entry.streamingText = assembleDeltas(entry.deltasBySeq);
        if (entry.activityState === "idle") {
          entry.activityState = "thinking";
        }
        commitIfActive(currentKey, entry);
        return;
      }

      if (event.kind === "activityChanged") {
        if (event.threadId !== threadId) return;
        const entry = getOrCreateEntry(currentKey);
        if (entry.turnId !== null && entry.turnId !== event.turnId) {
          entry.deltasBySeq.clear();
          entry.streamingText = "";
          entry.requestId = null;
          entry.lastError = null;
          entry.isStopping = false;
          entry.stopInFlight = false;
        }
        entry.turnId = event.turnId;
        entry.activityState = event.state;
        entry.activityLabel = event.label;
        if (event.state === "idle") {
          entry.isStopping = false;
          entry.stopInFlight = false;
        }
        commitIfActive(currentKey, entry);
        return;
      }

      if (event.kind === "turnAssistant") {
        if (event.threadId !== threadId) return;
        const entry = getOrCreateEntry(currentKey);
        entry.deltasBySeq.clear();
        entry.streamingText = "";
        entry.turnId = null;
        entry.requestId = null;
        entry.activityState = "idle";
        entry.activityLabel = undefined;
        entry.isStopping = false;
        entry.stopInFlight = false;
        entry.lastError = null;
        commitIfActive(currentKey, entry);
        onReconcileRef.current?.();
        return;
      }

      if (event.kind === "turnError") {
        if (event.threadId !== threadId) return;
        const entry = getOrCreateEntry(currentKey);
        entry.deltasBySeq.clear();
        entry.streamingText = "";
        entry.turnId = null;
        entry.requestId = null;
        entry.activityState = "idle";
        entry.activityLabel = undefined;
        entry.isStopping = false;
        entry.stopInFlight = false;
        entry.lastError = event.error;
        commitIfActive(currentKey, entry);
        onReconcileRef.current?.();
      }
    });

    return () => {
      unsubscribe();
    };
  }, [activeKey, client, commitIfActive, getOrCreateEntry, threadId]);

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
  }, [activeKey, client, fallbackPollMs, getOrCreateEntry, threadId, usingFallback]);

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
            entry.activityState = "idle";
            entry.activityLabel = undefined;
          }
        }
      } else {
        entry.isStopping = false;
        entry.lastError = res.error.message;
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
