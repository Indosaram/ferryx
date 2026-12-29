// Multi-pane input broadcast: one human keystroke stream sent to every selected pane.
//
// Panes are resolved to their daemon session and deduplicated by `backendSessionId`, so two
// leaves (or mirrors) showing the same session receive the input exactly once. Ordinary terminal
// panes go through the one existing input path, `terminalInputQueue.enqueue`, with the queue's
// per-session caps applied to each target independently; agent-controlled panes go through the
// daemon's agent-control delivery (ScheduledSend / AgentControlOp), which owns the human-draft
// protection, so a broadcast never types over a draft. Every target's outcome is reported on its
// own, and only targets that provably failed before any byte was written are offered for retry.

import { invoke } from "@tauri-apps/api/core";
import { useSyncExternalStore } from "react";

import {
  NativeTerminalQueueOverflowError,
  NativeTerminalStaleGenerationError,
  terminalInputQueue,
} from "../lib/nativeTerminalInputQueue";

export interface PaneBroadcastSnapshot {
  readonly selectedLeafIds: ReadonlySet<string>;
}

export interface PaneBroadcastStore {
  readonly subscribe: (listener: () => void) => () => void;
  readonly getSnapshot: () => PaneBroadcastSnapshot;
  readonly toggle: (leafId: string) => void;
  readonly add: (leafIds: Iterable<string>) => void;
  readonly remove: (leafId: string) => void;
  /** Leaves broadcast mode (banner button or Escape) by clearing the selection. */
  readonly clear: () => void;
}

/** Broadcast mode is on while at least two panes are selected. */
export const MIN_BROADCAST_TARGETS = 2;

export function isBroadcastActive(selectedLeafIds: ReadonlySet<string>): boolean {
  return selectedLeafIds.size >= MIN_BROADCAST_TARGETS;
}

export function createPaneBroadcastStore(): PaneBroadcastStore {
  let snapshot: PaneBroadcastSnapshot = { selectedLeafIds: new Set<string>() };
  const listeners = new Set<() => void>();

  const commit = (next: Set<string>) => {
    const current = snapshot.selectedLeafIds;
    if (next.size === current.size && [...next].every((leafId) => current.has(leafId))) return;
    snapshot = { selectedLeafIds: next };
    for (const listener of Array.from(listeners)) listener();
  };

  return {
    subscribe: (listener) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    getSnapshot: () => snapshot,
    toggle: (leafId) => {
      const next = new Set(snapshot.selectedLeafIds);
      if (next.has(leafId)) next.delete(leafId);
      else next.add(leafId);
      commit(next);
    },
    add: (leafIds) => {
      const next = new Set(snapshot.selectedLeafIds);
      for (const leafId of leafIds) next.add(leafId);
      commit(next);
    },
    remove: (leafId) => {
      const next = new Set(snapshot.selectedLeafIds);
      next.delete(leafId);
      commit(next);
    },
    clear: () => commit(new Set()),
  };
}

export const paneBroadcastStore = createPaneBroadcastStore();

export function usePaneBroadcastSelection(store: PaneBroadcastStore = paneBroadcastStore): ReadonlySet<string> {
  return useSyncExternalStore(store.subscribe, store.getSnapshot, store.getSnapshot).selectedLeafIds;
}

/** Queue operation name of broadcast writes; marks them as human-origin input. */
export const BROADCAST_OPERATION_NAME = "human-broadcast-input";

export interface BroadcastPayload {
  readonly text: string;
}

export interface ResolvedBroadcastTarget {
  readonly leafId: string;
  readonly backendSessionId: string;
  /** Routed through agent-control delivery instead of a raw terminal write. */
  readonly isAgentControlled: boolean;
  /** The person has an unsent draft in this pane. */
  readonly draftHeld: boolean;
  /** Connection generation for the input queue's stale-write guard. */
  readonly generation?: number | null;
}

export type BroadcastRoute = "terminal" | "agent";

export type AgentControlDispatchOutcome =
  | { readonly status: "sent" }
  | { readonly status: "queued"; readonly reason: string }
  | { readonly status: "failed"; readonly reason: string; readonly preWrite: boolean }
  | { readonly status: "unknown"; readonly reason: string };

interface DeliveredBase {
  readonly leafId: string;
  readonly backendSessionId: string;
  readonly route: BroadcastRoute;
}

export type BroadcastTargetOutcome =
  | (DeliveredBase & { readonly status: "sent" })
  | (DeliveredBase & { readonly status: "queued"; readonly reason: string })
  | (DeliveredBase & { readonly status: "failed"; readonly reason: string; readonly preWrite: boolean })
  | (DeliveredBase & { readonly status: "unknown"; readonly reason: string })
  | {
      readonly leafId: string;
      readonly backendSessionId: string;
      readonly route: BroadcastRoute;
      readonly status: "deduplicated";
      readonly primaryLeafId: string;
    }
  | {
      readonly leafId: string;
      readonly backendSessionId: null;
      readonly route: null;
      readonly status: "failed";
      readonly reason: "TARGET_UNRESOLVED";
      readonly preWrite: true;
    };

export type BroadcastStatus = BroadcastTargetOutcome["status"];

export interface BroadcastReceipt {
  /** One entry per selected leaf, in selection order. */
  readonly targets: readonly BroadcastTargetOutcome[];
  readonly uniqueSessionCount: number;
  readonly counts: Readonly<Record<BroadcastStatus, number>>;
  /** Leaves whose input provably never reached the session; `sent` and `unknown` never appear. */
  readonly retryableLeafIds: readonly string[];
}

/** Same contract as `terminalInputQueue.enqueue` for the arguments a broadcast uses. */
export type BroadcastEnqueue = (
  sessionId: string,
  generation: number | null,
  payloadBytes: number,
  operation: (requestId: string) => Promise<void>,
  customRequestId?: string,
  operationName?: string,
) => Promise<void>;

export type BroadcastWriteInput = (
  target: ResolvedBroadcastTarget,
  payload: BroadcastPayload,
  requestId: string,
) => Promise<void>;

export type DispatchAgentControl = (
  target: ResolvedBroadcastTarget,
  payload: BroadcastPayload,
) => Promise<AgentControlDispatchOutcome>;

export interface BroadcastInputArgs {
  readonly selectedLeafIds: Iterable<string>;
  readonly resolveTarget: (
    leafId: string,
  ) => ResolvedBroadcastTarget | null | Promise<ResolvedBroadcastTarget | null>;
  readonly payload: BroadcastPayload;
  /** Defaults to the singleton `terminalInputQueue`; there is no second input queue. */
  readonly enqueue?: BroadcastEnqueue;
  /** Required for agent-controlled panes; without it they fail before any write. */
  readonly dispatchAgentControl?: DispatchAgentControl;
  /** The PTY write inside the queued operation. Defaults to `cmd_native_terminal_send_input`. */
  readonly writeInput?: BroadcastWriteInput;
}

const defaultEnqueue: BroadcastEnqueue = (sessionId, generation, payloadBytes, operation, customRequestId, operationName) =>
  terminalInputQueue.enqueue(sessionId, generation, payloadBytes, operation, customRequestId, operationName);

const defaultWriteInput: BroadcastWriteInput = (target, payload, requestId) =>
  invoke<void>("cmd_native_terminal_send_input", {
    sessionId: target.backendSessionId,
    input: { text: payload.text },
    ...(target.generation != null ? { generation: target.generation } : {}),
    requestId,
  });

const textEncoder = new TextEncoder();

function preWriteReason(error: unknown): string {
  if (error instanceof NativeTerminalQueueOverflowError) return "QUEUE_FULL";
  if (error instanceof NativeTerminalStaleGenerationError) return "STALE_GENERATION";
  return "QUEUE_REJECTED";
}

async function sendToTerminal(
  target: ResolvedBroadcastTarget,
  payload: BroadcastPayload,
  enqueue: BroadcastEnqueue,
  writeInput: BroadcastWriteInput,
): Promise<BroadcastTargetOutcome> {
  const base = { leafId: target.leafId, backendSessionId: target.backendSessionId, route: "terminal" as const };
  if (target.draftHeld) return { ...base, status: "failed", reason: "HUMAN_DRAFT_HELD", preWrite: true };
  if (terminalInputQueue.isTailOfLostLine(target.backendSessionId, payload.text)) {
    return { ...base, status: "failed", reason: "QUEUE_REJECTED", preWrite: true };
  }
  let writeStarted = false;
  try {
    await enqueue(
      target.backendSessionId,
      target.generation ?? null,
      textEncoder.encode(payload.text).byteLength,
      async (requestId) => {
        writeStarted = true;
        await writeInput(target, payload, requestId);
      },
      undefined,
      BROADCAST_OPERATION_NAME,
    );
    return { ...base, status: "sent" };
  } catch (error: unknown) {
    // Once the write was issued its bytes may have reached the PTY; retrying could double them.
    if (writeStarted) return { ...base, status: "unknown", reason: "WRITE_OUTCOME_UNKNOWN" };
    return { ...base, status: "failed", reason: preWriteReason(error), preWrite: true };
  }
}

async function sendToAgent(
  target: ResolvedBroadcastTarget,
  payload: BroadcastPayload,
  dispatchAgentControl: DispatchAgentControl | undefined,
): Promise<BroadcastTargetOutcome> {
  const base = { leafId: target.leafId, backendSessionId: target.backendSessionId, route: "agent" as const };
  if (!dispatchAgentControl) {
    return { ...base, status: "failed", reason: "AGENT_CONTROL_UNAVAILABLE", preWrite: true };
  }
  try {
    return { ...base, ...(await dispatchAgentControl(target, payload)) };
  } catch {
    return { ...base, status: "unknown", reason: "AGENT_CONTROL_DISPATCH_REJECTED" };
  }
}

async function resolveSafely(
  resolveTarget: BroadcastInputArgs["resolveTarget"],
  leafId: string,
): Promise<ResolvedBroadcastTarget | null> {
  try {
    return await resolveTarget(leafId);
  } catch (error: unknown) {
    console.warn("Broadcast target resolution failed:", leafId, error);
    return null;
  }
}

function emptyCounts(): Record<BroadcastStatus, number> {
  return { sent: 0, queued: 0, failed: 0, unknown: 0, deduplicated: 0 };
}

export function isRetryableOutcome(outcome: BroadcastTargetOutcome): boolean {
  return outcome.status === "failed" && outcome.preWrite;
}

export async function broadcastInputToLeaves(args: BroadcastInputArgs): Promise<BroadcastReceipt> {
  const leafIds = [...new Set(args.selectedLeafIds)];
  const enqueue = args.enqueue ?? defaultEnqueue;
  const writeInput = args.writeInput ?? defaultWriteInput;
  const resolved = await Promise.all(leafIds.map((leafId) => resolveSafely(args.resolveTarget, leafId)));

  const outcomes: Array<BroadcastTargetOutcome | null> = leafIds.map(() => null);
  const primaries = new Map<string, ResolvedBroadcastTarget>();
  const deliveries: Array<{ index: number; target: ResolvedBroadcastTarget }> = [];
  leafIds.forEach((leafId, index) => {
    const target = resolved[index];
    if (!target) {
      outcomes[index] = {
        leafId,
        backendSessionId: null,
        route: null,
        status: "failed",
        reason: "TARGET_UNRESOLVED",
        preWrite: true,
      };
      return;
    }
    const primary = primaries.get(target.backendSessionId);
    if (primary) {
      outcomes[index] = {
        leafId,
        backendSessionId: target.backendSessionId,
        route: primary.isAgentControlled ? "agent" : "terminal",
        status: "deduplicated",
        primaryLeafId: primary.leafId,
      };
      return;
    }
    const normalized = { ...target, leafId };
    primaries.set(target.backendSessionId, normalized);
    deliveries.push({ index, target: normalized });
  });

  const settled = await Promise.allSettled(
    deliveries.map(({ target }) =>
      target.isAgentControlled
        ? sendToAgent(target, args.payload, args.dispatchAgentControl)
        : sendToTerminal(target, args.payload, enqueue, writeInput),
    ),
  );
  settled.forEach((result, position) => {
    const { index, target } = deliveries[position];
    outcomes[index] =
      result.status === "fulfilled"
        ? result.value
        : {
            leafId: target.leafId,
            backendSessionId: target.backendSessionId,
            route: target.isAgentControlled ? "agent" : "terminal",
            status: "unknown",
            reason: "BROADCAST_INTERNAL_ERROR",
          };
  });

  const targets = outcomes.filter((outcome): outcome is BroadcastTargetOutcome => outcome !== null);
  const counts = emptyCounts();
  for (const outcome of targets) counts[outcome.status] += 1;
  return {
    targets,
    uniqueSessionCount: primaries.size,
    counts,
    retryableLeafIds: targets.filter(isRetryableOutcome).map((outcome) => outcome.leafId),
  };
}

/** Re-sends to the receipt's retryable leaves only; `sent` and `unknown` targets are never retried. */
export function retryFailedBroadcast(
  receipt: BroadcastReceipt,
  args: Omit<BroadcastInputArgs, "selectedLeafIds">,
): Promise<BroadcastReceipt> {
  return broadcastInputToLeaves({ ...args, selectedLeafIds: receipt.retryableLeafIds });
}
