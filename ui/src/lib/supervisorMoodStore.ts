// External mood store keyed by supervisorId, updated from stored chat turns and decision counts.
// Consumers subscribe via `useSyncExternalStore`.
import { useSyncExternalStore } from "react";

import { isStandalonePost, type ChatEvent } from "./supervisorChatTypes";

export type SupervisorMood = "blocked" | "working" | "thinking" | "done" | "idle";

interface MoodRecord {
  pendingDecisions: number;
  handlingCount: number;
  /** A person's message is stored and its reply is not yet. */
  awaitingReply: boolean;
  settledDone: boolean;
}

function emptyRecord(): MoodRecord {
  return { pendingDecisions: 0, handlingCount: 0, awaitingReply: false, settledDone: false };
}

function deriveMood(record: MoodRecord | undefined): SupervisorMood {
  if (!record) return "idle";
  if (record.pendingDecisions > 0) return "blocked";
  if (record.handlingCount > 0) return "working";
  if (record.awaitingReply) return "thinking";
  if (record.settledDone) return "done";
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

/** Update the mood of `supervisorId` from an incoming `ChatEvent`. */
export function observeSupervisorChatEvent(supervisorId: string, event: ChatEvent): void {
  if (!supervisorId || isStandalonePost(event)) return;
  const rec = getOrCreate(supervisorId);
  switch (event.kind) {
    case "turnUser":
      rec.awaitingReply = true;
      rec.settledDone = false;
      break;
    case "turnAssistant":
      rec.awaitingReply = false;
      rec.settledDone = true;
      break;
    case "turnError":
      rec.awaitingReply = false;
      rec.settledDone = false;
      break;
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

export function getSupervisorMood(supervisorId: string): SupervisorMood {
  return derivedCache.get(supervisorId) ?? deriveMood(records.get(supervisorId));
}

export function subscribeSupervisorMood(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** React hook backed by `useSyncExternalStore` for one supervisor's mood. */
export function useSupervisorMood(supervisorId: string): SupervisorMood {
  return useSyncExternalStore(
    subscribeSupervisorMood,
    () => getSupervisorMood(supervisorId),
    () => "idle",
  );
}

/** Reset all tracked moods (for unit tests). */
export function resetSupervisorMoodStoreForTest(): void {
  records.clear();
  derivedCache.clear();
  notify();
}
