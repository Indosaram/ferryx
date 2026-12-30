import { useEffect, useRef } from "react";
import { listen } from "../events";
import type { SyncErrorEvent } from "../types";

interface NewEmailsPayload {
  account_id: string;
  message_ids: string[];
}

/** A scheduler event about one queued item (`send-later-*`, `agent-send-*`). */
export interface ScheduledItemEvent {
  id: string;
  account_id?: string;
  email_id?: string | null;
  error: string;
}

/** A dead-lettered offline mutation the backend gave up on (contract C1 `mutationFailed`). */
export interface MutationFailedEvent {
  account_id: string;
  email_ids: string[];
  op: string;
  error: string;
}

export type AgentSendEventKind = "queued" | "sent" | "cancelled" | "failed";

export interface BackfillProgressEvent {
  account_id: string;
  state: "started" | "progress" | "completed" | "error";
  completed: number;
  total: number;
  error?: string;
}

export interface OutboxStatusEvent {
  account_id: string;
  count: number;
  error?: string;
}

interface UseAutoSyncOptions {
  onNewEmails?: (accountId: string, messageIds: string[]) => void;
  onSyncStarted?: (accountId: string | null) => void;
  onSyncCompleted?: (accountId: string | null) => void;
  onSyncError?: (event: SyncErrorEvent) => void;
  onConnectionError?: (accountId: string, error: string, errorType: SyncErrorEvent["error_type"] | string) => void;
  onSnoozeTriggered?: (emailIds: string[]) => void;
  onReminderTriggered?: (items: Array<[string, string]>) => void;
  onSendLaterSent?: (id: string) => void;
  onSendLaterFailed?: (data: { id: string; error: string }) => void;
  onSendLaterUncertain?: (data: ScheduledItemEvent) => void;
  onAgentSendEvent?: (kind: AgentSendEventKind, data: ScheduledItemEvent) => void;
  onMutationFailed?: (data: MutationFailedEvent) => void;
  onBackfillEvent?: (event: BackfillProgressEvent) => void;
  onOutboxEvent?: (kind: "queued" | "flushed" | "failed", data: OutboxStatusEvent) => void;
}

type SyncErrorPayload = SyncErrorEvent | string;

function normalizeSyncErrorPayload(payload: SyncErrorPayload): SyncErrorEvent {
  if (typeof payload === "string") {
    return { account_id: "", error: payload, error_type: "other" };
  }

  return payload;
}

function accountOf(payload: unknown): string | null {
  if (payload && typeof payload === "object" && "account_id" in payload) {
    const id = (payload as { account_id?: unknown }).account_id;
    return typeof id === "string" && id ? id : null;
  }
  return null;
}

const AGENT_SEND_EVENTS: ReadonlyArray<[string, AgentSendEventKind]> = [
  ["agent-send-queued", "queued"],
  ["agent-send-sent", "sent"],
  ["agent-send-cancelled", "cancelled"],
  ["agent-send-failed", "failed"],
];

export function useAutoSync(options: UseAutoSyncOptions) {
  const optionsRef = useRef(options);

  useEffect(() => {
    optionsRef.current = options;
  }, [options]);

  useEffect(() => {
    let active = true;
    const unlisteners: Array<() => void> = [];

    /** Subscribes one event; returns false when the hook unmounted while it was subscribing. */
    const add = async <T,>(name: string, onEvent: (payload: T) => void): Promise<boolean> => {
      const unlisten = await listen<T>(name, (event) => {
        if (active) onEvent(event.payload);
      });
      if (!active) {
        unlisten();
        return false;
      }
      unlisteners.push(unlisten);
      return true;
    };

    const setup = async () => {
      const o = () => optionsRef.current;
      const subscriptions: Array<Promise<boolean>> = [];
      const register = <T,>(name: string, onEvent: (payload: T) => void) => {
        subscriptions.push(add<T>(name, onEvent).catch(() => false));
      };

      if (o().onNewEmails) register<NewEmailsPayload>("new-emails", (p) => o().onNewEmails?.(p.account_id, p.message_ids));
      if (o().onSyncStarted) register<unknown>("sync-started", (p) => o().onSyncStarted?.(accountOf(p)));
      if (o().onSyncCompleted) register<unknown>("sync-completed", (p) => o().onSyncCompleted?.(accountOf(p)));
      if (o().onSyncError) register<SyncErrorPayload>("sync-error", (p) => o().onSyncError?.(normalizeSyncErrorPayload(p)));
      if (o().onConnectionError) {
        register<{ account_id: string; error: string; error_type: string }>("connection-error", (p) =>
          o().onConnectionError?.(p.account_id, p.error, p.error_type),
        );
      }
      register<string[]>("snooze-triggered", (p) => o().onSnoozeTriggered?.(p));
      register<Array<[string, string]>>("reminder-triggered", (p) => o().onReminderTriggered?.(p));
      register<string>("send-later-sent", (p) => o().onSendLaterSent?.(p));
      register<{ id: string; error: string }>("send-later-failed", (p) => o().onSendLaterFailed?.(p));
      register<ScheduledItemEvent>("send-later-uncertain", (p) => o().onSendLaterUncertain?.(p));
      for (const [name, kind] of AGENT_SEND_EVENTS) {
        register<ScheduledItemEvent>(name, (p) => o().onAgentSendEvent?.(kind, p));
      }
      register<MutationFailedEvent>("mutation-failed", (p) => o().onMutationFailed?.(p));
      if (o().onBackfillEvent) {
        for (const state of ["started", "progress", "completed", "error"] as const) {
          register<BackfillProgressEvent>(`backfill-${state}`, (p) =>
            o().onBackfillEvent?.({ ...p, state }),
          );
        }
      }
      if (o().onOutboxEvent) {
        for (const kind of ["queued", "flushed", "failed"] as const) {
          register<OutboxStatusEvent>(`outbox-${kind}`, (p) => o().onOutboxEvent?.(kind, p));
        }
      }

      await Promise.all(subscriptions);
    };

    void setup();

    return () => {
      active = false;
      for (const unlisten of unlisteners) {
        unlisten();
      }
    };
  }, []);
}
