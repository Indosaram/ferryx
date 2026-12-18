// What the phone's chat panel last showed (its open thread and the sends waiting in a standby's
// queue), for the Session screen's supervisor strip, which renders where the panel is not.
import { useSyncExternalStore } from "react";

import type { SessionStripChat } from "../home/SupervisorSessionStrip";

let current: SessionStripChat | null = null;
const listeners = new Set<() => void>();

function same(a: SessionStripChat | null, b: SessionStripChat | null): boolean {
  return a?.threadTitle === b?.threadTitle && a?.queued === b?.queued && a?.queueMachineLabel === b?.queueMachineLabel;
}

/** Called by the chat panel whenever its thread or queue changes. */
export function publishPhoneChatPresence(next: SessionStripChat | null): void {
  const value = next && (next.threadTitle !== null || next.queued > 0) ? next : null;
  if (same(value, current)) return;
  current = value;
  for (const listener of [...listeners]) listener();
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

const read = () => current;

/** The strip's chat line source: the panel's thread and queue, or null when it shows neither. */
export function usePhoneChatPresence(): SessionStripChat | null {
  return useSyncExternalStore(subscribe, read, read);
}
