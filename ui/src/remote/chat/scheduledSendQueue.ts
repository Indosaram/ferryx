/**
 * A pane's queued chat messages. The owning daemon keeps them and types them itself, so this
 * module only asks it to list, add and change rows, and moves the messages an earlier build
 * kept in this device's storage into that queue.
 */
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { referenceDraftKey, referenceTargetKey, type ReferenceTargetRef } from "./referenceTypes";

export const SEND_QUEUE_CAPABILITY = "sendQueueV1";
export const SEND_QUEUE_UNSUPPORTED =
  "Update Ferryx on this computer to queue messages. Your text is still here.";

/** The storage key prefix of the on-device queue this build no longer writes. */
export const LEGACY_FOLLOW_UP_STORAGE_PREFIX = "ferryx.referenceChat.followUp:";

export interface ScheduledSendRow {
  readonly id: string;
  readonly text: string;
  readonly state: "queued" | "sending" | "unknown" | "failed";
  readonly reason?: string | null;
}

export type SendQueueParams =
  | { readonly action: "list" }
  | { readonly action: "enqueue"; readonly text: string; readonly unconfirmed?: boolean; readonly migrated?: boolean }
  | { readonly action: "edit"; readonly id: string; readonly text: string }
  | { readonly action: "remove" | "sendNow" | "retry"; readonly id: string };

export interface SendQueueData {
  readonly rows: readonly ScheduledSendRow[];
}

export type SendQueueReply =
  | { readonly ok: true; readonly data: unknown }
  | { readonly ok: false; readonly code: string; readonly message: string };

/** Posts one queue request for `target`; an enqueue or retry takes `requestId` as its row id. */
export type SendQueueCall = (
  target: ReferenceTargetRef,
  params: SendQueueParams,
  requestId: string,
) => Promise<SendQueueReply>;

export const newSendQueueRequestId = (): string =>
  globalThis.crypto?.randomUUID?.() ?? `${Date.now().toString(36)}-${Math.random().toString(36).slice(2)}`;

export function parseSendQueueRows(data: unknown): readonly ScheduledSendRow[] | null {
  const rows = (data as { rows?: unknown } | null)?.rows;
  if (!Array.isArray(rows)) return null;
  return rows.filter(
    (row): row is ScheduledSendRow =>
      typeof row?.id === "string" &&
      typeof row.text === "string" &&
      (row.state === "queued" || row.state === "sending" || row.state === "unknown" || row.state === "failed"),
  );
}

interface LegacyRow {
  readonly id: string;
  readonly text: string;
  readonly ownerId?: unknown;
  readonly epoch?: unknown;
  readonly phase?: unknown;
  readonly requestId?: unknown;
}

type LegacyStorage = Pick<Storage, "getItem" | "setItem" | "removeItem">;

function legacyRows(raw: string | null): readonly LegacyRow[] | null {
  if (raw === null) return null;
  try {
    const stored = JSON.parse(raw) as { version?: unknown; messages?: unknown } | null;
    if (stored?.version !== 1 || !Array.isArray(stored.messages)) return null;
    return stored.messages.filter(
      (row): row is LegacyRow => typeof row?.id === "string" && typeof row.text === "string",
    );
  } catch {
    // A value this build cannot read is left where it is.
    return null;
  }
}

const migrations = new Map<string, Promise<string | null>>();

/** Refusals that prove the host queued nothing. Any other failure may have queued the row. */
const NOTHING_QUEUED = new Set([
  "INVALID_REQUEST",
  "REQUEST_CONFLICT",
  "NOT_FOUND",
  "FORBIDDEN",
  "UNAUTHORIZED",
  "UNSUPPORTED",
  "TARGET_EXPIRED",
  "CONTROL_CONFLICT",
  "HOST_UNAVAILABLE",
  "DAEMON_UPGRADE_REQUIRED",
]);

/** Rewrites one stored row (`null` removes it), reading again in case another window wrote. */
function rewriteLegacyRow(storage: LegacyStorage, key: string, id: string, next: LegacyRow | null): void {
  const rows = legacyRows(storage.getItem(key)) ?? [];
  const left = rows.flatMap((row) => (row.id !== id ? [row] : next === null ? [] : [next]));
  if (left.length === 0) storage.removeItem(key);
  else storage.setItem(key, JSON.stringify({ version: 1, messages: left }));
}

/** Answers why the first row that stayed behind was refused, or `null` when none was. */
async function moveLegacyRows(
  target: ReferenceTargetRef,
  call: SendQueueCall,
  storage: LegacyStorage,
): Promise<string | null> {
  const key = LEGACY_FOLLOW_UP_STORAGE_PREFIX + referenceDraftKey(target);
  const stored = legacyRows(storage.getItem(key));
  if (stored === null) return null;
  if (stored.length === 0) storage.removeItem(key);
  let refusal: string | null = null;
  for (const row of stored) {
    // Only a row that never started, for this same owner and daemon incarnation, is still safe
    // to send by itself. Anything else waits for the person.
    const unconfirmed =
      row.phase !== "queued" || row.ownerId !== target.target.ownerId || row.epoch !== target.target.epoch;
    const requestId = typeof row.requestId === "string" ? row.requestId : row.id;
    const enqueue = (held: boolean) =>
      call(target, { action: "enqueue", text: row.text, unconfirmed: held, migrated: true }, requestId);
    // Marked before the host is asked: if this client dies in between, the row comes back as
    // unconfirmed and is never sent by itself a second time.
    rewriteLegacyRow(storage, key, row.id, { ...row, phase: "unknown" });
    let reply = await enqueue(unconfirmed);
    if (!reply.ok && reply.code === "UNSUPPORTED" && !unconfirmed) {
      // A pane with no agent takes the message only as one the person has to send.
      refusal ??= reply.message;
      reply = await enqueue(true);
    }
    if (reply.ok) rewriteLegacyRow(storage, key, row.id, null);
    else {
      refusal ??= reply.message;
      if (NOTHING_QUEUED.has(reply.code)) rewriteLegacyRow(storage, key, row.id, row);
    }
  }
  return refusal;
}

/**
 * Moves this pane's on-device queue into the daemon's, keeping request ids and order. Answers
 * the host's refusal when a message could not be moved; its text stays stored.
 */
export function migrateLegacyFollowUpQueue(
  target: ReferenceTargetRef,
  call: SendQueueCall,
  storage: LegacyStorage = window.localStorage,
): Promise<string | null> {
  const key = referenceDraftKey(target);
  const running = migrations.get(key);
  if (running) return running;
  const run = moveLegacyRows(target, call, storage).finally(() => migrations.delete(key));
  migrations.set(key, run);
  return run;
}

/** Moves the on-device queue of every pane of a connected host, opened or not. */
export function useLegacyFollowUpMigration({
  targets,
  call,
  enabled,
  onRefused,
}: {
  readonly targets: readonly ReferenceTargetRef[];
  readonly call: SendQueueCall;
  readonly enabled: boolean;
  readonly onRefused: (message: string) => void;
}): void {
  const latest = useRef({ targets, call, onRefused });
  latest.current = { targets, call, onRefused };
  const panes = targets.map(referenceTargetKey).join("\n");
  useEffect(() => {
    if (!enabled) return;
    for (const target of latest.current.targets) {
      void migrateLegacyFollowUpQueue(target, latest.current.call).then(
        (refusal) => {
          if (refusal !== null) latest.current.onRefused(refusal);
        },
        (error: unknown) => console.warn("queued messages were not moved yet", error),
      );
    }
  }, [enabled, panes]);
}

const NO_ROWS: readonly ScheduledSendRow[] = [];

/**
 * The target's queue as the daemon holds it. It moves any on-device rows once the host is
 * known to keep a queue, then re-reads every `pollMs` while the page is visible.
 */
export function useSendQueue({
  target,
  call,
  enabled,
  pollMs,
  onMigrationRefused,
}: {
  readonly target: ReferenceTargetRef | null;
  readonly call: SendQueueCall;
  readonly enabled: boolean;
  readonly pollMs: number;
  readonly onMigrationRefused: (at: ReferenceTargetRef, message: string) => void;
}) {
  const targetKey = target === null ? null : referenceTargetKey(target);
  const [state, setState] = useState<{ key: string | null; rows: readonly ScheduledSendRow[] }>({
    key: null,
    rows: NO_ROWS,
  });
  const callRef = useRef(call);
  callRef.current = call;
  const targetRef = useRef(target);
  targetRef.current = target;
  const refusedRef = useRef(onMigrationRefused);
  refusedRef.current = onMigrationRefused;

  const run = useCallback(
    async (
      at: ReferenceTargetRef,
      params: SendQueueParams,
      requestId: string = newSendQueueRequestId(),
    ): Promise<SendQueueReply> => {
      let reply: SendQueueReply;
      try {
        reply = await callRef.current(at, params, requestId);
      } catch (error) {
        reply = {
          ok: false,
          code: "OPERATION_OUTCOME_UNKNOWN",
          message: error instanceof Error ? error.message : "The queue request was not answered.",
        };
      }
      if (reply.ok) {
        const rows = parseSendQueueRows(reply.data);
        const key = referenceTargetKey(at);
        const current = targetRef.current;
        if (rows !== null && current !== null && referenceTargetKey(current) === key) setState({ key, rows });
      }
      return reply;
    },
    [],
  );

  useEffect(() => {
    const at = targetRef.current;
    if (at === null || !enabled) return;
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const read = async () => {
      if (timer !== null) clearTimeout(timer);
      timer = null;
      if (stopped || document.hidden) return;
      await run(targetRef.current ?? at, { action: "list" });
      if (!stopped && pollMs > 0 && !document.hidden) timer = setTimeout(() => void read(), pollMs);
    };
    const visibility = () => void read();
    void migrateLegacyFollowUpQueue(at, callRef.current)
      .then(
        (refusal) => {
          if (refusal !== null) refusedRef.current(at, refusal);
        },
        (error: unknown) => console.warn("queued messages were not moved yet", error),
      )
      .then(read);
    document.addEventListener("visibilitychange", visibility);
    return () => {
      stopped = true;
      if (timer !== null) clearTimeout(timer);
      document.removeEventListener("visibilitychange", visibility);
    };
  }, [enabled, pollMs, run, targetKey]);

  const rows = state.key === targetKey ? state.rows : NO_ROWS;
  return useMemo(() => ({ rows, run }), [rows, run]);
}
