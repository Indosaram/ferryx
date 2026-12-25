// External mood store keyed by supervisorId, updated from live ChatEvents and decision counts.
// Consumers subscribe via `useSyncExternalStore`, and polling fallbacks gate on `hasActiveWorkingBots()`
// so idle supervisors do zero background polling.
import { useSyncExternalStore } from "react";

import type { ActivityState, ChatEvent } from "./supervisorChatTypes";

export type SupervisorMood = "blocked" | "working" | "thinking" | "done" | "idle";

interface MoodRecord {
  pendingDecisions: number;
  handlingCount: number;
  activityState: ActivityState;
  activeToolCallIds: Set<string>;
  isStreaming: boolean;
  settledDone: boolean;
}

function emptyRecord(): MoodRecord {
  return {
    pendingDecisions: 0,
    handlingCount: 0,
    activityState: "idle",
    activeToolCallIds: new Set(),
    isStreaming: false,
    settledDone: false,
  };
}

function deriveMood(record: MoodRecord | undefined): SupervisorMood {
  if (!record) return "idle";
  if (record.pendingDecisions > 0 || record.activityState === "waiting_for_input") {
    return "blocked";
  }
  if (
    record.activityState === "running_tool" ||
    record.activeToolCallIds.size > 0 ||
    record.handlingCount > 0
  ) {
    return "working";
  }
  if (record.activityState === "thinking" || record.isStreaming) {
    return "thinking";
  }
  if (record.settledDone) {
    return "done";
  }
  return "idle";
}

const records = new Map<string, MoodRecord>();
const derivedCache = new Map<string, SupervisorMood>();
const listeners = new Set<() => void>();

function notify() {
  for (const listener of [...listeners]) {
    listener();
  }
}

function getOrCreate(supervisorId: string): MoodRecord {
  let rec = records.get(supervisorId);
  if (!rec) {
    rec = emptyRecord();
    records.set(supervisorId, rec);
  }
  return rec;
}

function recomputeAndEmit(supervisorId: string): void {
  const prev = derivedCache.get(supervisorId) ?? "idle";
  const next = deriveMood(records.get(supervisorId));
  if (prev === next) return;
  derivedCache.set(supervisorId, next);
  notify();
}

/** Update live mood state for `supervisorId` from an incoming `ChatEvent`. */
export function observeSupervisorChatEvent(supervisorId: string, event: ChatEvent): void {
  if (!supervisorId) return;
  const rec = getOrCreate(supervisorId);

  switch (event.kind) {
    case "turnDelta":
      rec.isStreaming = true;
      rec.settledDone = false;
      if (rec.activityState === "idle") rec.activityState = "thinking";
      break;
    case "toolCallUpdated":
      rec.isStreaming = true;
      rec.settledDone = false;
      if (event.status === "running" || event.status === "pending" || event.status === "in_progress") {
        rec.activeToolCallIds.add(event.callId);
        rec.activityState = "running_tool";
      } else {
        rec.activeToolCallIds.delete(event.callId);
        if (rec.activeToolCallIds.size === 0 && rec.activityState === "running_tool") {
          rec.activityState = "thinking";
        }
      }
      break;
    case "activityChanged":
      rec.activityState = event.state;
      if (event.state === "idle") {
        rec.isStreaming = false;
        rec.activeToolCallIds.clear();
      } else {
        rec.settledDone = false;
      }
      break;
    case "turnAssistant":
      rec.isStreaming = false;
      rec.activityState = "idle";
      rec.activeToolCallIds.clear();
      rec.settledDone = true;
      break;
    case "turnError":
    case "turnCancelled":
      rec.isStreaming = false;
      rec.activityState = "idle";
      rec.activeToolCallIds.clear();
      rec.settledDone = false;
      break;
    case "turnUser":
      rec.settledDone = false;
      break;
    case "outboxChanged":
    case "memoryChanged":
      return;
  }

  recomputeAndEmit(supervisorId);
}

/** Update decision and active handling counts for `supervisorId` from panel snapshots or shelves. */
export function setSupervisorDecisions(
  supervisorId: string,
  pendingDecisions: number,
  handlingCount?: number,
): void {
  if (!supervisorId) return;
  const rec = getOrCreate(supervisorId);
  rec.pendingDecisions = Math.max(0, pendingDecisions);
  if (handlingCount !== undefined) {
    rec.handlingCount = Math.max(0, handlingCount);
  }
  recomputeAndEmit(supervisorId);
}

/** Clear a settled `done` mood back to `idle` (e.g. after viewing the reply). */
export function clearSupervisorDone(supervisorId: string): void {
  const rec = records.get(supervisorId);
  if (!rec || !rec.settledDone) return;
  rec.settledDone = false;
  recomputeAndEmit(supervisorId);
}

/** Reset stale live streaming/tool activity back to idle (e.g. after a reconnect snapshot confirms idle). */
export function resetSupervisorStreaming(supervisorId: string): void {
  const rec = records.get(supervisorId);
  if (!rec) return;
  rec.isStreaming = false;
  rec.activityState = "idle";
  rec.activeToolCallIds.clear();
  recomputeAndEmit(supervisorId);
}

export function getSupervisorMood(supervisorId: string): SupervisorMood {
  return derivedCache.get(supervisorId) ?? deriveMood(records.get(supervisorId));
}

export function subscribeSupervisorMood(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** React hook backed by `useSyncExternalStore` for one supervisor's live mood. */
export function useSupervisorMood(supervisorId: string): SupervisorMood {
  return useSyncExternalStore(
    subscribeSupervisorMood,
    () => getSupervisorMood(supervisorId),
    () => "idle",
  );
}

/**
 * True when at least one tracked supervisor is actively working, thinking, or blocked on a decision.
 * Fallback pollers call this to ensure 0 idle polling when every supervisor is idle or settled.
 */
export function hasActiveWorkingBots(): boolean {
  for (const id of records.keys()) {
    const mood = getSupervisorMood(id);
    if (mood === "working" || mood === "thinking" || mood === "blocked") {
      return true;
    }
  }
  return false;
}

/** Reset all tracked moods (for unit tests). */
export function resetSupervisorMoodStoreForTest(): void {
  records.clear();
  derivedCache.clear();
  notify();
}
